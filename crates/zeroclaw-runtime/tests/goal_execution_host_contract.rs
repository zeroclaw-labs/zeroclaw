use std::sync::{
    Arc, Mutex, Once,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use async_trait::async_trait;
use std::{collections::VecDeque, path::PathBuf, sync::Mutex as StdMutex};
use tempfile::TempDir;
use tokio::{
    sync::Notify,
    time::{Duration, timeout},
};
use zeroclaw_api::model_provider::ChatMessage;
use zeroclaw_api::turn_stop::{TurnStop, TurnStopCode};
use zeroclaw_commands::goal::GoalCommand;
use zeroclaw_config::{
    api_error::{ConfigApiCode, ConfigApiError},
    cost::CostTracker,
    goal::{GoalBudgetLimits as ConfigGoalBudgetLimits, GoalConfig},
    live::LiveConfig,
    providers::ModelProviderRef,
    schema::{AliasedAgentConfig, Config, MatrixConfig, OpenAIModelProviderConfig},
};
use zeroclaw_goal::accounting::{
    GoalAccountingFailure, GoalOperationAccounting, GoalOperationAccountingFactory,
    GoalOperationRequest, GoalOperationSettlement,
};
use zeroclaw_goal::task::GoalPolicyTarget;
use zeroclaw_goal::{
    GoalController, GoalExecutionHost, GoalExecutionOutcome, GoalExecutionRestartCoordinator,
    GoalExecutionScope, GoalExecutionSupervisor, GoalHostSettings, GoalHostSettingsSource,
    GoalIngressContext, GoalIngressPrincipal, GoalOperationScope, GoalParentTurn,
    GoalParentTurnCheckpoint, GoalParentTurnKind, GoalParentTurnResult, GoalPauseReason,
    GoalResponse, GoalRuntime, GoalSessionBinding, GoalSessionDriver, GoalSessionExecutionLease,
    GoalSessionKey, GoalSessionLease, GoalVerifierResult, GoalVerifierTurn,
    control::goal_parent_turn_input, task::GoalBlockerKind,
};
use zeroclaw_infra::{session_backend::SessionBackend, session_sqlite::SqliteSessionBackend};
use zeroclaw_runtime::control_plane::{
    GoalAccountingState, GoalPauseState, GoalTaskRecord, GoalTaskRegistry, GoalTransitionResult,
    SqliteTaskStore, TaskContinuationContext, TaskRecord, TaskStatus,
};
use zeroclaw_runtime::goal_accounting::{
    ModelProviderGoalUsagePricer, RuntimeGoalOperationAccountingFactory,
};

#[path = "support/goal_transition_fault.rs"]
mod goal_transition_fault;
use goal_transition_fault::{
    FinishFaultPauseGate, FinishFaultRegistry, FinishFaultReleaseGate,
    OriginalCurrentGoalReadFailure, OriginalTransitionFailure, WorkerTransitionFailure,
};

struct RecordingDriver {
    binding: GoalSessionBinding,
    binds: AtomicUsize,
    execution_acquires: AtomicUsize,
}

#[derive(Clone, Copy)]
enum OriginalFailurePoint {
    History,
    Acquisition,
    ResumeAppend,
    HistoryDeliveryFailure,
    HostParent,
    HostVerifier,
    // This is private persistence, never an ordinary host publication.
    HostCandidate,
    CandidateTransition,
    EmptyCandidate,
    HostParentTransition,
    HostVerifierTransition,
    HistoryWorkerTransition,
    CandidateWorkerTransition,
    IncompleteBeforeExecution,
    ReacquisitionFailure,
    ProtocolVerdict,
    AccountingVerdict,
    PricingVerdict,
    CancelledParent,
    ParentFencedPending,
    ParentPendingUnfenced,
}

impl OriginalFailurePoint {
    fn transition_fault(self) -> Option<&'static str> {
        match self {
            Self::HostParentTransition => Some("parent_operation_failed"),
            Self::HostVerifierTransition => Some("verifier_operation_failed"),
            Self::HistoryWorkerTransition => Some("executor_failed"),
            Self::CandidateTransition => Some("candidate_persistence_failed"),
            _ => None,
        }
    }

    fn reason(self) -> (&'static str, zeroclaw_goal::GoalFailureReason) {
        use zeroclaw_goal::GoalFailureReason;
        match self {
            Self::HostParent => (
                "parent_operation_failed",
                GoalFailureReason::AgentOperationFailed,
            ),
            Self::HostVerifier => (
                "verifier_operation_failed",
                GoalFailureReason::VerifierOperationFailed,
            ),
            Self::HostCandidate => (
                "candidate_persistence_failed",
                GoalFailureReason::CandidatePersistenceFailed,
            ),
            Self::EmptyCandidate => ("candidate_empty", GoalFailureReason::EmptyAgentResponse),
            Self::ProtocolVerdict => (
                "verifier_protocol_invalid",
                GoalFailureReason::VerifierResponseInvalid,
            ),
            Self::AccountingVerdict => (
                "accounting_missing_or_invalid",
                GoalFailureReason::AccountingIncomplete,
            ),
            Self::PricingVerdict => ("pricing_unavailable", GoalFailureReason::PricingIncomplete),
            Self::ParentFencedPending | Self::ParentPendingUnfenced => (
                "accounting_outcome_unknown",
                GoalFailureReason::OperationOutcomeUnknown,
            ),
            Self::CancelledParent => ("operator_cancel", GoalFailureReason::Other),
            _ => ("executor_failed", GoalFailureReason::ExecutorFailed),
        }
    }
}

#[derive(Debug)]
struct OriginalExecutionFailure;

impl std::fmt::Display for OriginalExecutionFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("distinctive original execution failure")
    }
}

impl std::error::Error for OriginalExecutionFailure {}

const MISSING_SETTLEMENT_ERROR: &str = "Goal accounting is missing after a durable usage settlement; no further Goal model call will be admitted: operation accounting state is Missing";

fn original_native_chain(point: OriginalFailurePoint) -> &'static str {
    match point {
        OriginalFailurePoint::HostParentTransition => {
            "distinctive original Goal transition failure: Goal parent operation failed: distinctive original execution failure"
        }
        OriginalFailurePoint::HostVerifierTransition => {
            "distinctive original Goal transition failure: Goal verifier operation failed: distinctive original execution failure"
        }
        OriginalFailurePoint::CandidateTransition
        | OriginalFailurePoint::CandidateWorkerTransition => {
            "distinctive original Goal transition failure: distinctive original execution failure"
        }
        OriginalFailurePoint::ParentFencedPending => {
            "Goal accounting is incomplete: an earlier Goal model call has not settled; no further Goal model call will be admitted: Goal parent operation failed: distinctive original execution failure"
        }
        _ => "distinctive original execution failure",
    }
}

#[derive(Default)]
struct OriginalOperationCounts {
    history: AtomicUsize,
    parent: AtomicUsize,
    append: AtomicUsize,
    committed: AtomicUsize,
    verifier: AtomicUsize,
}

struct OriginalErrorDriver {
    binding: GoalSessionBinding,
    point: OriginalFailurePoint,
    acquires: AtomicUsize,
    events: Arc<Mutex<Vec<&'static str>>>,
    published: Arc<Notify>,
    store: Arc<SqliteTaskStore>,
    parent_gate: Option<Arc<OriginalParentGate>>,
    counts: Arc<OriginalOperationCounts>,
}

#[derive(Default)]
struct OriginalParentGate {
    observed: Notify,
    released: Notify,
    notice_observed: Notify,
    notice_released: Notify,
}

struct OriginalErrorLease {
    session_key: GoalSessionKey,
    point: OriginalFailurePoint,
    events: Arc<Mutex<Vec<&'static str>>>,
    published: Arc<Notify>,
    store: Arc<SqliteTaskStore>,
    parent_gate: Option<Arc<OriginalParentGate>>,
    counts: Arc<OriginalOperationCounts>,
}

#[async_trait]
impl GoalSessionExecutionLease for OriginalErrorLease {
    async fn checkpoint_refused_parent_turn(
        &mut self,
        _scope: &zeroclaw_goal::GoalExecutionScope,
    ) -> anyhow::Result<()> {
        anyhow::bail!("fixture does not own a refused parent checkpoint")
    }

    fn session_key(&self) -> &GoalSessionKey {
        &self.session_key
    }

    async fn canonical_history(
        &mut self,
        _input: &zeroclaw_goal::control::GoalParentTurnInput,
    ) -> anyhow::Result<Vec<zeroclaw_api::model_provider::ChatMessage>> {
        self.counts.history.fetch_add(1, Ordering::SeqCst);
        assert!(!matches!(
            self.point,
            OriginalFailurePoint::ResumeAppend
                | OriginalFailurePoint::IncompleteBeforeExecution
                | OriginalFailurePoint::ReacquisitionFailure
        ));
        match self.point {
            OriginalFailurePoint::HostParent
            | OriginalFailurePoint::HostVerifier
            | OriginalFailurePoint::HostCandidate
            | OriginalFailurePoint::CandidateTransition
            | OriginalFailurePoint::EmptyCandidate
            | OriginalFailurePoint::HostParentTransition
            | OriginalFailurePoint::HostVerifierTransition
            | OriginalFailurePoint::CandidateWorkerTransition
            | OriginalFailurePoint::ProtocolVerdict
            | OriginalFailurePoint::AccountingVerdict
            | OriginalFailurePoint::PricingVerdict
            | OriginalFailurePoint::CancelledParent
            | OriginalFailurePoint::ParentFencedPending
            | OriginalFailurePoint::ParentPendingUnfenced => Ok(Vec::new()),
            _ => Err(OriginalExecutionFailure.into()),
        }
    }

    async fn append_resume_response(&mut self, response: String) -> anyhow::Result<()> {
        assert!(matches!(self.point, OriginalFailurePoint::ResumeAppend));
        assert_eq!(response, "First line\nSecond line");
        self.events.lock().unwrap().push("resume_append");
        Err(OriginalExecutionFailure.into())
    }

    async fn run_parent_turn(
        &mut self,
        operation: &GoalOperationScope,
        turn: GoalParentTurn,
    ) -> anyhow::Result<GoalParentTurnResult> {
        self.counts.parent.fetch_add(1, Ordering::SeqCst);
        match self.point {
            OriginalFailurePoint::HostParent | OriginalFailurePoint::HostParentTransition => {
                self.events.lock().unwrap().push("host_error");
                Err(OriginalExecutionFailure.into())
            }
            OriginalFailurePoint::HostVerifier
            | OriginalFailurePoint::HostVerifierTransition
            | OriginalFailurePoint::HostCandidate
            | OriginalFailurePoint::CandidateTransition
            | OriginalFailurePoint::CandidateWorkerTransition => {
                Ok(GoalParentTurnResult::from_continuation_prefix(
                    "parent candidate".into(),
                    turn.working_history,
                ))
            }
            OriginalFailurePoint::EmptyCandidate => Ok(
                GoalParentTurnResult::from_continuation_prefix(String::new(), turn.working_history),
            ),
            OriginalFailurePoint::ProtocolVerdict => {
                Ok(GoalParentTurnResult::from_continuation_prefix(
                    "parent candidate".into(),
                    turn.working_history,
                ))
            }
            OriginalFailurePoint::AccountingVerdict | OriginalFailurePoint::PricingVerdict => {
                use zeroclaw_goal::accounting::{
                    GOAL_OPERATION_ACCOUNTING, GoalOperationRequest, GoalOperationSettlement,
                    GoalUsageEvent,
                };
                let accountant = GOAL_OPERATION_ACCOUNTING.with(Clone::clone).unwrap();
                accountant
                    .admit(GoalOperationRequest::new("configured", "model"))
                    .await?;
                let missing = matches!(self.point, OriginalFailurePoint::AccountingVerdict);
                let settlement = accountant
                    .settle(GoalOperationSettlement {
                        issues: Vec::new(),
                        accounting_state: if missing {
                            GoalAccountingState::Missing
                        } else {
                            GoalAccountingState::Complete
                        },
                        events: if missing {
                            Vec::new()
                        } else {
                            vec![GoalUsageEvent {
                                provider_ref: "unpriced-fallback".into(),
                                model: "unpriced-model".into(),
                                usage: zeroclaw_api::model_provider::TokenUsage {
                                    input_tokens: Some(5),
                                    output_tokens: Some(2),
                                    cached_input_tokens: Some(0),
                                    cache_creation_input_tokens: Some(0),
                                    ..Default::default()
                                },
                                pricing: zeroclaw_goal::accounting::GoalUsagePricing::RateSheet,
                            }]
                        },
                    })
                    .await;
                if let Err(error) = settlement {
                    assert!(missing);
                    let failure = error.downcast_ref::<GoalAccountingFailure>().unwrap();
                    assert_eq!(failure.accounting_state(), GoalAccountingState::Missing);
                    assert!(!failure.has_pending_operation());
                    assert!(error.downcast_ref::<OriginalExecutionFailure>().is_none());
                    assert_eq!(format!("{error:#}"), MISSING_SETTLEMENT_ERROR);
                    let goal = self
                        .store
                        .get_goal_task(operation.execution().task_id())
                        .await?
                        .unwrap();
                    assert_eq!(goal.accounting_state, GoalAccountingState::Missing);
                    assert!(goal.pending_call_id.is_none());
                    assert!(goal.pending_call_epoch.is_none());
                    self.events.lock().unwrap().push("host_error");
                    return Err(error);
                }
                assert!(!missing, "Missing settlement must return its typed failure");
                Ok(GoalParentTurnResult::from_continuation_prefix(
                    "parent candidate".into(),
                    turn.working_history,
                ))
            }
            OriginalFailurePoint::CancelledParent
            | OriginalFailurePoint::ParentFencedPending
            | OriginalFailurePoint::ParentPendingUnfenced => {
                if matches!(
                    self.point,
                    OriginalFailurePoint::ParentFencedPending
                        | OriginalFailurePoint::ParentPendingUnfenced
                ) {
                    let scope = operation.execution();
                    assert_eq!(
                        self.store
                            .admit_pending_operation(
                                scope.task_id(),
                                scope.session_id(),
                                scope.execution_epoch(),
                                "unsettled-parent-operation",
                            )
                            .await?,
                        GoalTransitionResult::Applied,
                    );
                }
                let gate = self.parent_gate.as_ref().unwrap();
                gate.observed.notify_one();
                gate.released.notified().await;
                let error = anyhow::Error::new(OriginalExecutionFailure);
                assert_eq!(error.to_string(), "distinctive original execution failure");
                self.events.lock().unwrap().push("host_error");
                Err(error)
            }
            _ => panic!("a pre-parent failure must not admit a parent operation"),
        }
    }

    async fn run_verifier(
        &mut self,
        _operation: &GoalOperationScope,
        _turn: GoalVerifierTurn,
    ) -> anyhow::Result<GoalVerifierResult> {
        self.counts.verifier.fetch_add(1, Ordering::SeqCst);
        if matches!(self.point, OriginalFailurePoint::ProtocolVerdict) {
            return Ok(GoalVerifierResult {
                response: "not a verifier response".into(),
                attribution: None,
            });
        }
        assert!(matches!(
            self.point,
            OriginalFailurePoint::HostVerifier | OriginalFailurePoint::HostVerifierTransition
        ));
        self.events.lock().unwrap().push("host_error");
        Err(OriginalExecutionFailure.into())
    }

    async fn append_parent_candidate(&mut self, _candidate: String) -> anyhow::Result<()> {
        self.counts.append.fetch_add(1, Ordering::SeqCst);
        match self.point {
            OriginalFailurePoint::HostCandidate
            | OriginalFailurePoint::CandidateTransition
            | OriginalFailurePoint::CandidateWorkerTransition => {
                Err(OriginalExecutionFailure.into())
            }
            OriginalFailurePoint::HostVerifier
            | OriginalFailurePoint::HostVerifierTransition
            | OriginalFailurePoint::ProtocolVerdict
            | OriginalFailurePoint::AccountingVerdict
            | OriginalFailurePoint::PricingVerdict => {
                self.counts.committed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            _ => panic!("a pre-parent failure must not persist a candidate"),
        }
    }

    async fn publish_goal_core_error(&mut self, error: &anyhow::Error) -> anyhow::Result<()> {
        assert!(error.downcast_ref::<OriginalTransitionFailure>().is_none());
        assert!(error.downcast_ref::<WorkerTransitionFailure>().is_none());
        if matches!(self.point, OriginalFailurePoint::IncompleteBeforeExecution) {
            assert_eq!(
                error.to_string(),
                "Goal execution begins with incomplete accounting"
            );
        } else {
            assert!(error.downcast_ref::<OriginalExecutionFailure>().is_some());
            let chain = format!("{error:#}");
            assert_eq!(chain, original_native_chain(self.point));
            assert_eq!(
                chain
                    .matches("distinctive original execution failure")
                    .count(),
                1
            );
            assert!(!chain.contains("distinctive worker Goal transition failure"));
        }
        self.events.lock().unwrap().push("original_error");
        if matches!(self.point, OriginalFailurePoint::HistoryDeliveryFailure) {
            anyhow::bail!("injected original-error delivery failure");
        }
        Ok(())
    }

    async fn publish_goal_notice(
        &mut self,
        notice: zeroclaw_goal::GoalExecutionNotice,
    ) -> anyhow::Result<()> {
        assert_eq!(
            notice,
            zeroclaw_goal::GoalExecutionNotice::Failed(self.point.reason().1)
        );
        if matches!(self.point, OriginalFailurePoint::ParentFencedPending) {
            let gate = self.parent_gate.as_ref().unwrap();
            gate.notice_observed.notify_one();
            gate.notice_released.notified().await;
        }
        self.events.lock().unwrap().push("failure_notice");
        self.published.notify_one();
        Ok(())
    }
}

#[async_trait]
impl GoalSessionDriver for OriginalErrorDriver {
    fn session_key(&self) -> &GoalSessionKey {
        self.binding.session_key()
    }

    async fn bind(&self, _ingress: &GoalIngressContext) -> anyhow::Result<GoalSessionLease> {
        Ok(GoalSessionLease::new(self.binding.clone(), ()))
    }

    async fn acquire_execution(
        &self,
        _ingress: &GoalIngressContext,
        _scope: &GoalExecutionScope,
        _checkpoint: &GoalParentTurnCheckpoint,
    ) -> anyhow::Result<Box<dyn GoalSessionExecutionLease>> {
        let attempt = self.acquires.fetch_add(1, Ordering::SeqCst);
        if matches!(self.point, OriginalFailurePoint::ReacquisitionFailure)
            || matches!(self.point, OriginalFailurePoint::Acquisition) && attempt == 0
        {
            return Err(OriginalExecutionFailure.into());
        }
        Ok(Box::new(OriginalErrorLease {
            session_key: self.binding.session_key().clone(),
            point: self.point,
            events: Arc::clone(&self.events),
            published: Arc::clone(&self.published),
            store: Arc::clone(&self.store),
            parent_gate: self.parent_gate.clone(),
            counts: Arc::clone(&self.counts),
        }))
    }
}

fn assert_original_execution_error_precedes_failure_notice(
    point: OriginalFailurePoint,
) -> impl std::future::Future<Output = ()> {
    assert_original_execution_error_for_ingress(point, matrix_ingress())
}

async fn assert_original_execution_error_for_ingress(
    point: OriginalFailurePoint,
    ingress: GoalIngressContext,
) {
    static LOG_INIT: Once = Once::new();
    LOG_INIT.call_once(|| {
        zeroclaw_log::try_install_capture_subscriber();
        drop(zeroclaw_log::subscribe_or_install());
    });
    let mut log_events = zeroclaw_log::subscribe().unwrap();
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let pause_gate = matches!(point, OriginalFailurePoint::HistoryWorkerTransition)
        .then(|| Arc::new(FinishFaultPauseGate::default()));
    let worker_gate = matches!(point, OriginalFailurePoint::CandidateWorkerTransition)
        .then(|| Arc::new(FinishFaultReleaseGate::default()));
    let fault_registry = if let Some(gate) = &worker_gate {
        Some(Arc::new(FinishFaultRegistry::candidate_then_worker(
            Arc::clone(&store),
            Arc::clone(gate),
        )))
    } else {
        point.transition_fault().map(|reason| {
            let registry = FinishFaultRegistry::new(Arc::clone(&store), reason, None, None);
            Arc::new(match &pause_gate {
                Some(gate) => registry.with_pause_gate(Arc::clone(gate)),
                None => registry,
            })
        })
    };
    let registry: Arc<dyn GoalTaskRegistry> = match &fault_registry {
        Some(registry) => registry.clone(),
        None => store.clone(),
    };
    let runtime = GoalRuntime::new(Arc::clone(&registry));
    let live = LiveConfig::new(valid_goal_config(true));
    let settings_source = GoalHostSettingsSource::new(live.handle(), 42, "test-boot").unwrap();
    let snapshot = live.handle().snapshot();
    let settings = host_settings(&snapshot);
    let directory = TempDir::new().unwrap();
    let tracker = Arc::new(
        CostTracker::new(
            zeroclaw_config::schema::CostConfig {
                enabled: false,
                ..Default::default()
            },
            directory.path(),
        )
        .unwrap(),
    );
    let factory = Arc::new(
        RuntimeGoalOperationAccountingFactory::new(
            registry,
            Arc::clone(&tracker),
            "main",
            Arc::new(ModelProviderGoalUsagePricer::new(Arc::new(
                std::collections::HashMap::from([(
                    "configured".into(),
                    std::collections::HashMap::from([
                        ("model.input".into(), 1.0),
                        ("model.output".into(), 2.0),
                        ("model.cached_input".into(), 0.5),
                        ("model.cache_write".into(), 1.5),
                    ]),
                )]),
            ))),
        )
        .unwrap(),
    );
    let supervisor = GoalExecutionSupervisor::new(Arc::new(runtime.execution_engine(factory)));
    let events = Arc::new(Mutex::new(Vec::new()));
    let published = Arc::new(Notify::new());
    let parent_gate = matches!(
        point,
        OriginalFailurePoint::CancelledParent | OriginalFailurePoint::ParentFencedPending
    )
    .then(|| Arc::new(OriginalParentGate::default()));
    let driver = Arc::new(OriginalErrorDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        point,
        acquires: AtomicUsize::new(0),
        events: Arc::clone(&events),
        published: Arc::clone(&published),
        store: Arc::clone(&store),
        parent_gate: parent_gate.clone(),
        counts: Arc::new(OriginalOperationCounts::default()),
    });
    let mut started = supervisor
        .submit(
            &settings,
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "finish the admitted task".into(),
            },
        )
        .await
        .unwrap();
    let task_id = match started.response() {
        GoalResponse::Started(projection) => projection.task_id.clone(),
        response => panic!("expected start response, got {response:?}"),
    };
    if matches!(point, OriginalFailurePoint::ResumeAppend) {
        let paused = supervisor
            .submit(
                &settings,
                ingress.clone(),
                driver.clone(),
                GoalCommand::Pause { immediate: false },
            )
            .await
            .unwrap();
        assert!(matches!(paused.response(), GoalResponse::Paused(_)));
        started = supervisor
            .submit(
                &settings,
                ingress.clone(),
                driver.clone(),
                GoalCommand::Resume {
                    response: Some("First line\nSecond line".into()),
                },
            )
            .await
            .unwrap();
    }
    let epoch = match started.response() {
        GoalResponse::Started(projection) | GoalResponse::Resumed(projection) => {
            assert_eq!(projection.task_id, task_id);
            projection.execution_epoch
        }
        response => panic!("expected admitted execution, got {response:?}"),
    };
    let scope =
        GoalExecutionScope::new(&task_id, ingress.session_key().durable_id(), epoch).unwrap();
    if matches!(point, OriginalFailurePoint::IncompleteBeforeExecution) {
        assert_eq!(
            store
                .admit_pending_operation(&task_id, scope.session_id(), epoch, "precheck-operation")
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        assert_eq!(
            store
                .settle_pending_operation(
                    &task_id,
                    scope.session_id(),
                    epoch,
                    "precheck-operation",
                    GoalAccountingState::Missing
                )
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
    }
    supervisor
        .launch_after_response(&settings_source, &mut started)
        .await
        .unwrap();
    let completion = if let Some(gate) = parent_gate {
        timeout(Duration::from_secs(5), gate.observed.notified())
            .await
            .expect("the admitted parent must reach its error gate");
        let mut control = supervisor
            .submit(
                &settings,
                ingress.clone(),
                driver.clone(),
                if matches!(point, OriginalFailurePoint::CancelledParent) {
                    GoalCommand::Cancel
                } else {
                    GoalCommand::Pause { immediate: true }
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            control.response(),
            GoalResponse::TransitionPending(_)
        ));
        gate.released.notify_one();
        let (completion, transition) = timeout(Duration::from_secs(5), async {
            let drain = supervisor.drain(&scope);
            let transition = supervisor.launch_after_response(&settings_source, &mut control);
            if matches!(point, OriginalFailurePoint::CancelledParent) {
                return tokio::join!(biased; drain, transition);
            }

            // The host already rendered the original error. The Pause command
            // must not overtake the accounting failure notice.
            tokio::pin!(drain, transition);
            tokio::select! {
                _ = gate.notice_observed.notified() => {}
                result = &mut drain => panic!("the notice must still be in flight: {result:?}"),
            }
            assert_eq!(*events.lock().unwrap(), ["host_error"]);
            // This fixture uses the synchronous in-memory registry and no
            // other drainer holds finalization or worker-map ownership now.
            std::future::poll_fn(|cx| {
                assert!(
                    std::future::Future::poll(transition.as_mut(), cx).is_pending(),
                    "the command reply must not overtake the typed failure notice"
                );
                std::task::Poll::Ready(())
            })
            .await;
            gate.notice_released.notify_one();
            tokio::join!(drain, transition)
        })
        .await
        .expect("the fenced parent error must drain without a deadlock");
        let transition = transition.unwrap();
        if matches!(point, OriginalFailurePoint::ParentFencedPending) {
            let Some(GoalResponse::Terminal(projection)) = transition else {
                panic!("the pending Pause must report its exact failure: {transition:?}");
            };
            assert_eq!(projection.task_id, task_id);
            assert_eq!(projection.status, TaskStatus::Failed);
            assert_eq!(projection.execution_epoch, epoch + 2);
            events.lock().unwrap().push("terminal_reply");
        }
        completion
    } else if matches!(point, OriginalFailurePoint::ReacquisitionFailure) {
        timeout(Duration::from_secs(5), supervisor.drain(&scope))
            .await
            .expect("failed reacquisition must not strand the worker")
    } else if let Some(gate) = &pause_gate {
        timeout(Duration::from_secs(5), gate.observed.notified())
            .await
            .expect("the named worker terminal transition must reach the fault gate");
        assert_eq!(
            *events.lock().unwrap(),
            vec!["original_error"],
            "the held lease must deliver the history error before worker fallback"
        );
        let mut pause = supervisor
            .submit(
                &settings,
                ingress.clone(),
                driver.clone(),
                GoalCommand::Pause { immediate: true },
            )
            .await
            .unwrap();
        assert!(matches!(
            pause.response(),
            GoalResponse::TransitionPending(zeroclaw_goal::GoalPendingAction::Pause)
        ));
        let (completion, transition) = timeout(Duration::from_secs(5), async {
            // Capture the worker completion before the command's drainer
            // can retire it. Both drainers exercise the same finalization.
            tokio::join!(biased;
                supervisor.drain(&scope),
                supervisor.launch_after_response(&settings_source, &mut pause),
            )
        })
        .await
        .expect("a pause-fenced error must settle without a drain deadlock");
        let Some(GoalResponse::Paused(paused)) = transition.unwrap() else {
            panic!("the Complete operator pause must remain the late response");
        };
        assert_eq!(paused.task_id, task_id);
        assert_eq!(paused.execution_epoch, epoch + 1);
        assert_eq!(paused.pause_reason, Some(GoalPauseReason::OperatorPaused));
        completion
    } else if let Some(gate) = &worker_gate {
        timeout(Duration::from_secs(5), gate.observed.notified())
            .await
            .expect("the second fault must reach the actual worker fallback");
        let current = store
            .current_goal_for_session(scope.session_id())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.id, task_id);
        assert_eq!(current.status, TaskStatus::Running);
        assert_eq!(current.execution_epoch, epoch);
        let goal = store.get_goal_task(&task_id).await.unwrap().unwrap();
        assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
        assert!(goal.pending_call_id.is_none());
        assert!(goal.pending_call_epoch.is_none());
        assert!(events.lock().unwrap().is_empty());
        gate.released.notify_one();
        let completion = timeout(Duration::from_secs(5), supervisor.drain(&scope))
            .await
            .expect("drain must apply the third finish attempt without an operator pause");
        timeout(Duration::from_secs(5), published.notified())
            .await
            .expect("drain must publish the earliest candidate aggregate then failure notice");
        completion
    } else {
        timeout(Duration::from_secs(5), published.notified())
            .await
            .expect("the failed worker must publish its lifecycle notice");
        supervisor.drain(&scope).await
    };
    let session_id = ingress.session_key().durable_id();
    let task = store
        .current_goal_for_session(&session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.id, task_id);
    assert_eq!(
        task.status,
        if matches!(point, OriginalFailurePoint::CancelledParent) {
            TaskStatus::Cancelled
        } else if matches!(point, OriginalFailurePoint::HistoryWorkerTransition) {
            TaskStatus::Paused
        } else {
            TaskStatus::Failed
        }
    );
    assert_eq!(
        store
            .terminal_reason_for_session_goal(&task_id, &session_id)
            .await
            .unwrap()
            .as_deref(),
        if matches!(
            point,
            OriginalFailurePoint::CancelledParent | OriginalFailurePoint::HistoryWorkerTransition
        ) {
            None
        } else {
            Some(point.reason().0)
        }
    );
    if matches!(
        point,
        OriginalFailurePoint::HostCandidate
            | OriginalFailurePoint::CandidateTransition
            | OriginalFailurePoint::CandidateWorkerTransition
            | OriginalFailurePoint::AccountingVerdict
            | OriginalFailurePoint::HistoryWorkerTransition
    ) {
        assert_eq!(task.execution_epoch, epoch + 1);
    }
    let goal = store.get_goal_task(&task_id).await.unwrap().unwrap();
    assert_eq!(
        goal.accounting_state,
        if matches!(
            point,
            OriginalFailurePoint::IncompleteBeforeExecution
                | OriginalFailurePoint::AccountingVerdict
        ) {
            GoalAccountingState::Missing
        } else if matches!(point, OriginalFailurePoint::ParentFencedPending) {
            GoalAccountingState::OutcomeUnknown
        } else {
            GoalAccountingState::Complete
        }
    );
    assert!(goal.pending_call_id.is_none());
    assert!(goal.pending_call_epoch.is_none());
    if matches!(point, OriginalFailurePoint::HistoryWorkerTransition) {
        assert_eq!(goal.pause_reason, Some(GoalPauseReason::OperatorPaused));
    }
    assert_eq!(
        tracker
            .get_summary_for_task(&task_id)
            .unwrap()
            .request_count,
        usize::from(matches!(point, OriginalFailurePoint::PricingVerdict))
    );
    if matches!(
        point,
        OriginalFailurePoint::HostCandidate
            | OriginalFailurePoint::CandidateTransition
            | OriginalFailurePoint::CandidateWorkerTransition
            | OriginalFailurePoint::AccountingVerdict
            | OriginalFailurePoint::HistoryWorkerTransition
    ) {
        let history_failure = matches!(point, OriginalFailurePoint::HistoryWorkerTransition);
        let missing = matches!(point, OriginalFailurePoint::AccountingVerdict);
        assert_eq!(driver.counts.history.load(Ordering::SeqCst), 1);
        assert_eq!(
            driver.counts.parent.load(Ordering::SeqCst),
            usize::from(!history_failure)
        );
        assert_eq!(
            driver.counts.append.load(Ordering::SeqCst),
            usize::from(!history_failure && !missing)
        );
        assert_eq!(driver.counts.committed.load(Ordering::SeqCst), 0);
        assert_eq!(driver.counts.verifier.load(Ordering::SeqCst), 0);
    }
    if matches!(point, OriginalFailurePoint::PricingVerdict) {
        assert_eq!(
            tracker
                .get_strict_usage_totals_for_task_with_pricing(&task_id)
                .unwrap(),
            (7, 0.0, false)
        );
    }
    let expected_acquires = if matches!(point, OriginalFailurePoint::ReacquisitionFailure) {
        3
    } else if matches!(
        point,
        OriginalFailurePoint::HostParent
            | OriginalFailurePoint::HostVerifier
            | OriginalFailurePoint::HostCandidate
            | OriginalFailurePoint::HistoryWorkerTransition
            | OriginalFailurePoint::EmptyCandidate
            | OriginalFailurePoint::IncompleteBeforeExecution
            | OriginalFailurePoint::ProtocolVerdict
            | OriginalFailurePoint::AccountingVerdict
            | OriginalFailurePoint::PricingVerdict
            | OriginalFailurePoint::CancelledParent
    ) {
        1
    } else {
        2
    };
    assert_eq!(driver.acquires.load(Ordering::SeqCst), expected_acquires);
    let completion = completion.unwrap_err();
    let expected_completion = match point {
        OriginalFailurePoint::Acquisition | OriginalFailurePoint::ReacquisitionFailure => {
            "acquire Goal session execution lease: distinctive original execution failure"
        }
        OriginalFailurePoint::HostParent => {
            "Goal parent operation failed: distinctive original execution failure"
        }
        OriginalFailurePoint::HostVerifier => {
            "Goal verifier operation failed: distinctive original execution failure"
        }
        OriginalFailurePoint::HostCandidate => original_native_chain(point),
        OriginalFailurePoint::EmptyCandidate => "Goal parent returned an empty candidate",
        OriginalFailurePoint::HostParentTransition
        | OriginalFailurePoint::HostVerifierTransition
        | OriginalFailurePoint::CandidateTransition => original_native_chain(point),
        OriginalFailurePoint::HistoryWorkerTransition => {
            "distinctive original execution failure; failed to terminalize Goal executor failure: distinctive original Goal transition failure"
        }
        OriginalFailurePoint::CandidateWorkerTransition => {
            "distinctive original Goal transition failure: distinctive original execution failure; failed to terminalize Goal executor failure: distinctive worker Goal transition failure"
        }
        OriginalFailurePoint::IncompleteBeforeExecution => {
            "Goal execution begins with incomplete accounting"
        }
        OriginalFailurePoint::ProtocolVerdict => {
            "Goal verifier response is invalid: verifier response is not strict JSON: expected ident at line 1 column 2"
        }
        OriginalFailurePoint::AccountingVerdict => MISSING_SETTLEMENT_ERROR,
        OriginalFailurePoint::PricingVerdict => {
            "Goal cost budget lacks complete pricing for actual provider usage"
        }
        OriginalFailurePoint::ParentFencedPending => original_native_chain(point),
        OriginalFailurePoint::CancelledParent => {
            "Goal failure lost its execution fence: Goal parent operation failed: distinctive original execution failure"
        }
        _ => "distinctive original execution failure",
    };
    assert_eq!(format!("{completion:#}"), expected_completion);
    if let Some(registry) = fault_registry {
        assert_eq!(
            registry.fault_counts().0,
            if matches!(point, OriginalFailurePoint::CandidateWorkerTransition) {
                2
            } else {
                1
            },
            "each scripted transition must fail exactly once"
        );
        if matches!(point, OriginalFailurePoint::CandidateWorkerTransition) {
            assert_eq!(
                registry.attempts(),
                vec![
                    "candidate_persistence_failed",
                    "executor_failed",
                    "executor_failed"
                ]
            );
            assert_eq!(registry.applied(), 1);
        }
    }
    let expected_events = match point {
        OriginalFailurePoint::ResumeAppend => {
            vec!["resume_append", "original_error", "failure_notice"]
        }
        OriginalFailurePoint::HostParent
        | OriginalFailurePoint::HostVerifier
        | OriginalFailurePoint::AccountingVerdict => vec!["host_error", "failure_notice"],
        OriginalFailurePoint::EmptyCandidate
        | OriginalFailurePoint::ProtocolVerdict
        | OriginalFailurePoint::PricingVerdict => vec!["failure_notice"],
        OriginalFailurePoint::HostParentTransition
        | OriginalFailurePoint::HostVerifierTransition => {
            vec!["host_error", "original_error", "failure_notice"]
        }
        OriginalFailurePoint::ParentFencedPending => {
            vec!["host_error", "failure_notice", "terminal_reply"]
        }
        OriginalFailurePoint::ReacquisitionFailure => Vec::new(),
        OriginalFailurePoint::CancelledParent => vec!["host_error"],
        OriginalFailurePoint::HistoryWorkerTransition => vec!["original_error"],
        _ => vec!["original_error", "failure_notice"],
    };
    assert_eq!(*events.lock().unwrap(), expected_events,);
    let mut delivery_warnings = Vec::new();
    loop {
        match log_events.try_recv() {
            Ok(event) => {
                if event["attributes"]["task_id"] == task_id && event["severity_text"] == "WARN" {
                    delivery_warnings.push(event);
                }
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
            Err(error) => panic!("canonical log capture lost evidence: {error}"),
        }
    }
    let expected_warning = match point {
        OriginalFailurePoint::HistoryDeliveryFailure => Some(1),
        OriginalFailurePoint::ReacquisitionFailure => Some(2),
        _ => None,
    };
    if let Some(count) = expected_warning {
        assert_eq!(delivery_warnings.len(), count);
        for event in delivery_warnings {
            let attributes = &event["attributes"];
            assert_eq!(attributes.as_object().unwrap().len(), 5);
            assert_eq!(attributes["task_id"], task_id);
            assert_eq!(attributes["execution_epoch"], epoch);
            assert_eq!(
                attributes["error_key"],
                "goal_failure_notice_delivery_failed"
            );
            assert_eq!(
                event["message"],
                "[Goal failure publication diagnostic withheld]"
            );
            // The guarded delivery diagnostic carries only its stable key and exact
            // identity; this fixture engine has no text guard.
            assert_eq!(
                attributes["_file"].as_str().unwrap().replace('\\', "/"),
                "crates/zeroclaw-goal/src/control/goal_execution.rs"
            );
            assert!(attributes["_line"].as_u64().is_some_and(|line| line > 0));
        }
    }
}

#[tokio::test]
async fn original_history_error_precedes_failure_notice() {
    assert_original_execution_error_precedes_failure_notice(OriginalFailurePoint::History).await;
}

#[tokio::test]
async fn original_acquisition_error_precedes_failure_notice() {
    assert_original_execution_error_precedes_failure_notice(OriginalFailurePoint::Acquisition)
        .await;
}

#[tokio::test]
async fn original_resume_append_error_precedes_failure_notice() {
    assert_original_execution_error_precedes_failure_notice(OriginalFailurePoint::ResumeAppend)
        .await;
}

#[tokio::test]
async fn original_error_delivery_failure_still_publishes_notice_without_retry_on_drain() {
    assert_original_execution_error_precedes_failure_notice(
        OriginalFailurePoint::HistoryDeliveryFailure,
    )
    .await;
}

#[tokio::test]
async fn original_host_parent_error_is_not_handed_again() {
    assert_original_execution_error_precedes_failure_notice(OriginalFailurePoint::HostParent).await;
}

#[tokio::test]
async fn original_host_verifier_error_is_not_handed_again() {
    assert_original_execution_error_precedes_failure_notice(OriginalFailurePoint::HostVerifier)
        .await;
}

#[tokio::test]
async fn original_private_candidate_error_precedes_candidate_failure_notice() {
    assert_original_execution_error_precedes_failure_notice(OriginalFailurePoint::HostCandidate)
        .await;
}

#[tokio::test]
async fn original_private_candidate_transition_preserves_append_error() {
    assert_original_execution_error_precedes_failure_notice(
        OriginalFailurePoint::CandidateTransition,
    )
    .await;
}

#[tokio::test]
async fn original_empty_candidate_verdict_is_not_handed_as_core_error() {
    assert_original_execution_error_precedes_failure_notice(OriginalFailurePoint::EmptyCandidate)
        .await;
}

#[tokio::test]
async fn original_host_parent_transition_error_is_handed_after_host_error() {
    assert_original_execution_error_precedes_failure_notice(
        OriginalFailurePoint::HostParentTransition,
    )
    .await;
}

#[tokio::test]
async fn original_host_verifier_transition_error_is_handed_after_host_error() {
    assert_original_execution_error_precedes_failure_notice(
        OriginalFailurePoint::HostVerifierTransition,
    )
    .await;
}

#[tokio::test]
async fn original_history_error_wins_over_later_worker_transition_failure() {
    assert_original_execution_error_precedes_failure_notice(
        OriginalFailurePoint::HistoryWorkerTransition,
    )
    .await;
}

#[tokio::test]
async fn original_candidate_error_wins_over_reached_worker_transition_failure() {
    assert_original_execution_error_precedes_failure_notice(
        OriginalFailurePoint::CandidateWorkerTransition,
    )
    .await;
}

#[tokio::test]
async fn original_incomplete_accounting_precheck_error_precedes_failure_notice() {
    assert_original_execution_error_precedes_failure_notice(
        OriginalFailurePoint::IncompleteBeforeExecution,
    )
    .await;
}

#[tokio::test]
async fn original_reacquisition_failure_publishes_nothing_and_logs_delivery_failures() {
    assert_original_execution_error_precedes_failure_notice(
        OriginalFailurePoint::ReacquisitionFailure,
    )
    .await;
}

#[tokio::test]
async fn original_protocol_verdict_is_not_handed_as_core_error() {
    assert_original_execution_error_precedes_failure_notice(OriginalFailurePoint::ProtocolVerdict)
        .await;
}

#[tokio::test]
async fn original_accounting_verdict_is_not_handed_as_core_error() {
    assert_original_execution_error_precedes_failure_notice(
        OriginalFailurePoint::AccountingVerdict,
    )
    .await;
}

#[tokio::test]
async fn original_pricing_verdict_preserves_known_usage_without_core_error_handoff() {
    assert_original_execution_error_precedes_failure_notice(OriginalFailurePoint::PricingVerdict)
        .await;
}

#[tokio::test]
async fn original_cancelled_epoch_error_publishes_no_handoff_or_failure_notice() {
    assert_original_execution_error_precedes_failure_notice(OriginalFailurePoint::CancelledParent)
        .await;
}

#[tokio::test]
async fn original_fence_lost_error_precedes_outcome_unknown_notice() {
    assert_original_execution_error_precedes_failure_notice(
        OriginalFailurePoint::ParentFencedPending,
    )
    .await;
}

// Separate ingress cases ensure an expected Matrix failure cannot prevent
// execution of the equivalent ZeroCode control-plane fixture.
macro_rules! original_error_zerocode_case {
    ($name:ident, $point:ident) => {
        #[tokio::test]
        async fn $name() {
            assert_original_execution_error_for_ingress(
                OriginalFailurePoint::$point,
                zerocode_ingress("main"),
            )
            .await;
        }
    };
}

original_error_zerocode_case!(original_zerocode_history_error, History);
original_error_zerocode_case!(original_zerocode_acquisition_error, Acquisition);
original_error_zerocode_case!(original_zerocode_resume_append_error, ResumeAppend);
original_error_zerocode_case!(original_zerocode_delivery_failure, HistoryDeliveryFailure);
original_error_zerocode_case!(original_zerocode_host_parent_error, HostParent);
original_error_zerocode_case!(original_zerocode_host_verifier_error, HostVerifier);
original_error_zerocode_case!(original_zerocode_private_candidate_error, HostCandidate);
original_error_zerocode_case!(
    original_zerocode_private_candidate_transition,
    CandidateTransition
);
original_error_zerocode_case!(original_zerocode_empty_candidate_verdict, EmptyCandidate);
original_error_zerocode_case!(
    original_zerocode_parent_transition_error,
    HostParentTransition
);
original_error_zerocode_case!(
    original_zerocode_verifier_transition_error,
    HostVerifierTransition
);
original_error_zerocode_case!(
    original_zerocode_earliest_history_error,
    HistoryWorkerTransition
);
original_error_zerocode_case!(
    original_zerocode_candidate_error_wins_over_reached_worker_transition_failure,
    CandidateWorkerTransition
);
original_error_zerocode_case!(
    original_zerocode_accounting_precheck_error,
    IncompleteBeforeExecution
);
original_error_zerocode_case!(
    original_zerocode_reacquisition_failure,
    ReacquisitionFailure
);
original_error_zerocode_case!(original_zerocode_protocol_verdict, ProtocolVerdict);
original_error_zerocode_case!(original_zerocode_accounting_verdict, AccountingVerdict);
original_error_zerocode_case!(original_zerocode_pricing_verdict, PricingVerdict);
original_error_zerocode_case!(original_zerocode_cancelled_epoch_error, CancelledParent);
original_error_zerocode_case!(original_zerocode_fence_lost_error, ParentFencedPending);

#[derive(Clone, Copy)]
enum OrdinaryLimitRefusalPoint {
    Parent,
    ParentAfterPairedTool,
    Verifier,
    NonBudgetParent,
}

struct OrdinaryLimitDriver {
    binding: GoalSessionBinding,
    point: OrdinaryLimitRefusalPoint,
    checkpoints: Arc<AtomicUsize>,
    parent_calls: Arc<AtomicUsize>,
    verifier_calls: Arc<AtomicUsize>,
    candidate_appends: Arc<AtomicUsize>,
    core_errors: Arc<AtomicUsize>,
    notices: Arc<Mutex<Vec<zeroclaw_goal::GoalExecutionNotice>>>,
}

struct OrdinaryLimitLease {
    session_key: GoalSessionKey,
    point: OrdinaryLimitRefusalPoint,
    checkpoints: Arc<AtomicUsize>,
    parent_calls: Arc<AtomicUsize>,
    verifier_calls: Arc<AtomicUsize>,
    candidate_appends: Arc<AtomicUsize>,
    core_errors: Arc<AtomicUsize>,
    notices: Arc<Mutex<Vec<zeroclaw_goal::GoalExecutionNotice>>>,
}

impl OrdinaryLimitLease {
    fn refusal(&self, code: TurnStopCode) -> anyhow::Error {
        let error = TurnStop::fatal(code, "scripted ordinary turn stop").into();
        if code == TurnStopCode::BudgetExhausted {
            zeroclaw_goal::accounting::GoalOrdinarySpendRefusal::new(
                error,
                !matches!(self.point, OrdinaryLimitRefusalPoint::ParentAfterPairedTool),
            )
            .into()
        } else {
            error
        }
    }
}

#[async_trait]
impl GoalSessionExecutionLease for OrdinaryLimitLease {
    async fn checkpoint_refused_parent_turn(
        &mut self,
        _scope: &zeroclaw_goal::GoalExecutionScope,
    ) -> anyhow::Result<()> {
        assert!(matches!(
            self.point,
            OrdinaryLimitRefusalPoint::ParentAfterPairedTool
        ));
        self.checkpoints.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn session_key(&self) -> &GoalSessionKey {
        &self.session_key
    }

    async fn canonical_history(
        &mut self,
        _input: &zeroclaw_goal::control::GoalParentTurnInput,
    ) -> anyhow::Result<Vec<zeroclaw_api::model_provider::ChatMessage>> {
        Ok(Vec::new())
    }

    async fn append_resume_response(&mut self, _response: String) -> anyhow::Result<()> {
        panic!("the fixture resumes without a user response")
    }

    async fn run_parent_turn(
        &mut self,
        _operation: &GoalOperationScope,
        turn: GoalParentTurn,
    ) -> anyhow::Result<GoalParentTurnResult> {
        let call = self.parent_calls.fetch_add(1, Ordering::SeqCst);
        match self.point {
            OrdinaryLimitRefusalPoint::ParentAfterPairedTool if call == 0 => {
                let batch = zeroclaw_goal::tool_pairing::admit_goal_tool_batch(1)
                    .await?
                    .expect("Goal parent has a tool-pairing scope");
                batch.settle()?;
                self.core_errors.fetch_add(1, Ordering::SeqCst);
                Err(self.refusal(TurnStopCode::BudgetExhausted))
            }
            OrdinaryLimitRefusalPoint::Parent if call == 0 => {
                self.core_errors.fetch_add(1, Ordering::SeqCst);
                Err(self.refusal(TurnStopCode::BudgetExhausted))
            }
            OrdinaryLimitRefusalPoint::NonBudgetParent => {
                self.core_errors.fetch_add(1, Ordering::SeqCst);
                Err(self.refusal(TurnStopCode::ContextOverflow))
            }
            _ => Ok(GoalParentTurnResult::from_continuation_prefix(
                "completed candidate".into(),
                turn.working_history,
            )),
        }
    }

    async fn run_verifier(
        &mut self,
        _operation: &GoalOperationScope,
        _turn: GoalVerifierTurn,
    ) -> anyhow::Result<GoalVerifierResult> {
        let call = self.verifier_calls.fetch_add(1, Ordering::SeqCst);
        if matches!(self.point, OrdinaryLimitRefusalPoint::Verifier) && call == 0 {
            self.core_errors.fetch_add(1, Ordering::SeqCst);
            return Err(self.refusal(TurnStopCode::BudgetExhausted));
        }
        Ok(GoalVerifierResult {
            response: serde_json::json!({
                "decision": "complete",
                "reason": "The declared criterion is satisfied.",
                "blockers": [],
            })
            .to_string(),
            attribution: None,
        })
    }

    async fn append_parent_candidate(&mut self, _candidate: String) -> anyhow::Result<()> {
        self.candidate_appends.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn publish_goal_core_error(&mut self, _error: &anyhow::Error) -> anyhow::Result<()> {
        panic!("the host already surfaced the scripted turn stop")
    }

    async fn publish_goal_notice(
        &mut self,
        notice: zeroclaw_goal::GoalExecutionNotice,
    ) -> anyhow::Result<()> {
        self.notices.lock().unwrap().push(notice);
        Ok(())
    }
}

#[async_trait]
impl GoalSessionDriver for OrdinaryLimitDriver {
    fn session_key(&self) -> &GoalSessionKey {
        self.binding.session_key()
    }

    async fn bind(&self, _ingress: &GoalIngressContext) -> anyhow::Result<GoalSessionLease> {
        Ok(GoalSessionLease::new(self.binding.clone(), ()))
    }

    async fn acquire_execution(
        &self,
        _ingress: &GoalIngressContext,
        _scope: &GoalExecutionScope,
        _checkpoint: &GoalParentTurnCheckpoint,
    ) -> anyhow::Result<Box<dyn GoalSessionExecutionLease>> {
        Ok(Box::new(OrdinaryLimitLease {
            session_key: self.binding.session_key().clone(),
            point: self.point,
            checkpoints: Arc::clone(&self.checkpoints),
            parent_calls: Arc::clone(&self.parent_calls),
            verifier_calls: Arc::clone(&self.verifier_calls),
            candidate_appends: Arc::clone(&self.candidate_appends),
            core_errors: Arc::clone(&self.core_errors),
            notices: Arc::clone(&self.notices),
        }))
    }
}

struct FailingStatusTotalsReader;

#[async_trait]
impl zeroclaw_goal::accounting::GoalUsageTotalsReader for FailingStatusTotalsReader {
    async fn read_for_task(&self, _: &str) -> anyhow::Result<zeroclaw_goal::GoalUsageTotals> {
        anyhow::bail!("synthetic ledger read failure")
    }
}

async fn ordinary_limit_supervisor(
    point: OrdinaryLimitRefusalPoint,
    unavailable_totals: bool,
) -> (
    GoalExecutionSupervisor,
    Arc<SqliteTaskStore>,
    GoalHostSettingsSource,
    GoalIngressContext,
    Arc<OrdinaryLimitDriver>,
    TempDir,
) {
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let registry: Arc<dyn GoalTaskRegistry> = store.clone();
    let directory = TempDir::new().unwrap();
    let tracker = Arc::new(
        CostTracker::new(
            zeroclaw_config::schema::CostConfig {
                enabled: false,
                ..Default::default()
            },
            directory.path(),
        )
        .unwrap(),
    );
    let accounting = Arc::new(
        RuntimeGoalOperationAccountingFactory::new(
            Arc::clone(&registry),
            tracker,
            "main",
            Arc::new(ModelProviderGoalUsagePricer::new(Arc::default())),
        )
        .unwrap(),
    );
    let runtime = GoalRuntime::new(registry);
    let runtime = if unavailable_totals {
        runtime.with_usage_totals_reader(Arc::new(FailingStatusTotalsReader))
    } else {
        runtime
    };
    let supervisor = GoalExecutionSupervisor::new(Arc::new(runtime.execution_engine(accounting)));
    let ingress = zerocode_ingress("main");
    let driver = Arc::new(OrdinaryLimitDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        point,
        checkpoints: Arc::new(AtomicUsize::new(0)),
        parent_calls: Arc::new(AtomicUsize::new(0)),
        verifier_calls: Arc::new(AtomicUsize::new(0)),
        candidate_appends: Arc::new(AtomicUsize::new(0)),
        core_errors: Arc::new(AtomicUsize::new(0)),
        notices: Arc::new(Mutex::new(Vec::new())),
    });
    (
        supervisor,
        store,
        GoalHostSettingsSource::new(
            LiveConfig::new(valid_goal_config(true)).handle(),
            42,
            "test-boot",
        )
        .unwrap(),
        ingress,
        driver,
        directory,
    )
}

async fn assert_ordinary_limit_refusal_pauses_resumably(
    point: OrdinaryLimitRefusalPoint,
    unavailable_totals: bool,
) {
    let (supervisor, store, settings, ingress, driver, _directory) =
        ordinary_limit_supervisor(point, unavailable_totals).await;
    let mut started = supervisor
        .submit(
            &settings.snapshot().settings(),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Unlimited,
                objective: "complete the bounded fixture".into(),
            },
        )
        .await
        .unwrap();
    let (task_id, first_epoch) = match started.response() {
        GoalResponse::Started(projection) => {
            (projection.task_id.clone(), projection.execution_epoch)
        }
        response => panic!("expected started Goal, got {response:?}"),
    };
    supervisor
        .launch_after_response(&settings, &mut started)
        .await
        .unwrap();
    let first_scope =
        GoalExecutionScope::new(&task_id, ingress.session_key().durable_id(), first_epoch).unwrap();
    let first_outcome = supervisor.drain(&first_scope).await;
    let task = store
        .current_goal_for_session(first_scope.session_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.id, task_id);
    assert_eq!(task.status, TaskStatus::Paused);
    if unavailable_totals {
        let status = supervisor
            .submit(
                &settings.snapshot().settings(),
                ingress.clone(),
                driver.clone(),
                GoalCommand::Status,
            )
            .await
            .unwrap();
        let GoalResponse::Status(projection) = status.response() else {
            panic!("status remains available even when the usage ledger is unreadable");
        };
        assert!(projection.usage_totals.is_none());
    }
    let goal = store.get_goal_task(&task_id).await.unwrap().unwrap();
    assert_eq!(goal.pause_reason, Some(GoalPauseReason::BudgetExhausted));
    assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
    assert!(goal.pending_call_id.is_none() && goal.pending_call_epoch.is_none());
    assert!(goal.pending_tool_batch_id.is_none() && goal.pending_tool_epoch.is_none());
    assert_eq!(goal.blockers.len(), 1);
    assert_eq!(goal.blockers[0].kind, GoalBlockerKind::Budget);
    assert_eq!(first_outcome.unwrap(), GoalExecutionOutcome::BudgetPaused);
    assert_eq!(
        driver.checkpoints.load(Ordering::SeqCst),
        usize::from(matches!(
            point,
            OrdinaryLimitRefusalPoint::ParentAfterPairedTool
        ))
    );
    assert!(driver.notices.lock().unwrap().is_empty());
    assert_eq!(driver.parent_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        driver.verifier_calls.load(Ordering::SeqCst),
        usize::from(matches!(point, OrdinaryLimitRefusalPoint::Verifier))
    );
    assert_eq!(
        driver.candidate_appends.load(Ordering::SeqCst),
        usize::from(matches!(point, OrdinaryLimitRefusalPoint::Verifier))
    );
    assert_eq!(driver.core_errors.load(Ordering::SeqCst), 1);

    let mut resumed = supervisor
        .submit(
            &settings.snapshot().settings(),
            ingress,
            driver.clone(),
            GoalCommand::Resume { response: None },
        )
        .await
        .unwrap();
    let resumed_epoch = match resumed.response() {
        GoalResponse::Resumed(projection) => projection.execution_epoch,
        response => panic!("expected resumed Goal, got {response:?}"),
    };
    supervisor
        .launch_after_response(&settings, &mut resumed)
        .await
        .unwrap();
    let resumed_scope =
        GoalExecutionScope::new(&task_id, first_scope.session_id(), resumed_epoch).unwrap();
    assert_eq!(
        supervisor.drain(&resumed_scope).await.unwrap(),
        GoalExecutionOutcome::Completed
    );
    assert_eq!(
        store
            .current_goal_for_session(resumed_scope.session_id())
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Completed
    );
    assert_eq!(driver.parent_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        driver.verifier_calls.load(Ordering::SeqCst),
        if matches!(
            point,
            OrdinaryLimitRefusalPoint::Parent | OrdinaryLimitRefusalPoint::ParentAfterPairedTool
        ) {
            1
        } else {
            2
        }
    );
    assert_eq!(driver.core_errors.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn ordinary_cost_limit_refusal_of_the_parent_pauses_the_goal_resumably() {
    assert_ordinary_limit_refusal_pauses_resumably(OrdinaryLimitRefusalPoint::Parent, false).await;
}

#[tokio::test]
async fn ordinary_cost_limit_after_a_paired_tool_round_pauses_resumably() {
    assert_ordinary_limit_refusal_pauses_resumably(
        OrdinaryLimitRefusalPoint::ParentAfterPairedTool,
        false,
    )
    .await;
}

#[tokio::test]
async fn ordinary_cost_limit_refusal_of_the_verifier_pauses_the_goal_resumably() {
    assert_ordinary_limit_refusal_pauses_resumably(OrdinaryLimitRefusalPoint::Verifier, false)
        .await;
}

#[tokio::test]
async fn unreadable_usage_totals_do_not_hide_status_or_budget_pause() {
    assert_ordinary_limit_refusal_pauses_resumably(OrdinaryLimitRefusalPoint::Parent, true).await;
}

#[tokio::test]
async fn non_budget_turn_stop_from_the_parent_still_fails_the_goal() {
    let (supervisor, store, settings, ingress, driver, _directory) =
        ordinary_limit_supervisor(OrdinaryLimitRefusalPoint::NonBudgetParent, false).await;
    let mut started = supervisor
        .submit(
            &settings.snapshot().settings(),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Unlimited,
                objective: "preserve the terminal control".into(),
            },
        )
        .await
        .unwrap();
    let (task_id, epoch) = match started.response() {
        GoalResponse::Started(projection) => {
            (projection.task_id.clone(), projection.execution_epoch)
        }
        response => panic!("expected started Goal, got {response:?}"),
    };
    supervisor
        .launch_after_response(&settings, &mut started)
        .await
        .unwrap();
    let scope =
        GoalExecutionScope::new(&task_id, ingress.session_key().durable_id(), epoch).unwrap();
    let error = supervisor.drain(&scope).await.unwrap_err();
    assert!(format!("{error:#}").contains("scripted ordinary turn stop"));
    let task = store
        .current_goal_for_session(scope.session_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.status, TaskStatus::Failed);
    assert_eq!(
        store
            .terminal_reason_for_session_goal(&task_id, scope.session_id())
            .await
            .unwrap()
            .as_deref(),
        Some("parent_operation_failed")
    );
    let goal = store.get_goal_task(&task_id).await.unwrap().unwrap();
    assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
    assert!(goal.pending_call_id.is_none() && goal.pending_tool_batch_id.is_none());
    assert_eq!(
        driver.notices.lock().unwrap().as_slice(),
        [zeroclaw_goal::GoalExecutionNotice::Failed(
            zeroclaw_goal::GoalFailureReason::AgentOperationFailed,
        )]
    );
    assert_eq!(driver.parent_calls.load(Ordering::SeqCst), 1);
    assert_eq!(driver.verifier_calls.load(Ordering::SeqCst), 0);
    assert_eq!(driver.candidate_appends.load(Ordering::SeqCst), 0);
    assert_eq!(driver.core_errors.load(Ordering::SeqCst), 1);
}

#[derive(Clone, Copy)]
enum PendingParentControl {
    PauseNow,
    Restart,
    ExternalCancellation,
    Cancel,
    None,
}

async fn assert_pending_parent_control(ingress: GoalIngressContext, control: PendingParentControl) {
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let registry: Arc<dyn GoalTaskRegistry> = store.clone();
    let runtime = GoalRuntime::new(registry.clone());
    let settings = GoalHostSettingsSource::new(
        LiveConfig::new(valid_goal_config(true)).handle(),
        42,
        "test-boot",
    )
    .unwrap();
    let directory = TempDir::new().unwrap();
    let tracker = Arc::new(
        CostTracker::new(
            zeroclaw_config::schema::CostConfig {
                enabled: false,
                ..Default::default()
            },
            directory.path(),
        )
        .unwrap(),
    );
    let accounting = Arc::new(
        RuntimeGoalOperationAccountingFactory::new(
            registry,
            tracker,
            "main",
            Arc::new(ModelProviderGoalUsagePricer::new(Arc::default())),
        )
        .unwrap(),
    );
    let supervisor = Arc::new(GoalExecutionSupervisor::new(Arc::new(
        runtime.execution_engine(accounting),
    )));
    let events = Arc::new(Mutex::new(Vec::new()));
    let gate = Arc::new(OriginalParentGate::default());
    let driver = Arc::new(OriginalErrorDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        point: if matches!(control, PendingParentControl::None) {
            OriginalFailurePoint::ParentPendingUnfenced
        } else {
            OriginalFailurePoint::ParentFencedPending
        },
        acquires: AtomicUsize::new(0),
        events: events.clone(),
        published: Arc::new(Notify::new()),
        store: store.clone(),
        parent_gate: Some(gate.clone()),
        counts: Arc::new(OriginalOperationCounts::default()),
    });
    let mut start = supervisor
        .submit(
            &settings.snapshot().settings(),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "finish the admitted task".into(),
            },
        )
        .await
        .unwrap();
    let projection = match start.response() {
        GoalResponse::Started(projection) => projection.clone(),
        response => panic!("expected start, got {response:?}"),
    };
    let session_id = ingress.session_key().durable_id();
    let scope =
        GoalExecutionScope::new(&projection.task_id, &session_id, projection.execution_epoch)
            .unwrap();
    supervisor
        .launch_after_response(&settings, &mut start)
        .await
        .unwrap();
    timeout(Duration::from_secs(5), gate.observed.notified())
        .await
        .expect("pending parent must reach the gate");

    let drain_supervisor = supervisor.clone();
    let drain_session = session_id.clone();
    let drain = match control {
        PendingParentControl::PauseNow | PendingParentControl::Cancel => {
            let mut command = supervisor
                .submit(
                    &settings.snapshot().settings(),
                    ingress,
                    driver.clone(),
                    if matches!(control, PendingParentControl::Cancel) {
                        GoalCommand::Cancel
                    } else {
                        GoalCommand::Pause { immediate: true }
                    },
                )
                .await
                .unwrap();
            assert!(matches!(
                command.response(),
                GoalResponse::TransitionPending(_)
            ));
            ::zeroclaw_spawn::spawn!(async move {
                drain_supervisor
                    .launch_after_response(&settings, &mut command)
                    .await
            })
        }
        PendingParentControl::Restart => ::zeroclaw_spawn::spawn!(async move {
            drain_supervisor.pause_for_restart().await?;
            Ok(None)
        }),
        PendingParentControl::ExternalCancellation => ::zeroclaw_spawn::spawn!(async move {
            let target = drain_supervisor
                .capture_external_cancellation(&drain_session)
                .await?
                .expect("active Goal must have an external cancellation target");
            let cancellation = target.fence().await.drain().await;
            assert!(cancellation.operation_drained);
            if let Some(error) = cancellation.error {
                return Err(error);
            }
            if let Some(delivery) = cancellation.failure_notice {
                delivery.deliver().await?;
            }
            Ok(None)
        }),
        PendingParentControl::None => ::zeroclaw_spawn::spawn!(async move {
            drain_supervisor.drain(&scope).await.unwrap_err();
            Ok(None)
        }),
    };
    if !matches!(control, PendingParentControl::None) {
        timeout(Duration::from_secs(5), async {
            loop {
                let current = store
                    .current_goal_for_session(&session_id)
                    .await
                    .unwrap()
                    .unwrap();
                if current.status != TaskStatus::Running {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("control must commit its fence before releasing the parent");
    }
    gate.released.notify_one();
    gate.notice_released.notify_one();
    let late = timeout(Duration::from_secs(5), drain)
        .await
        .expect("the sole drainer must finish without deadlock")
        .unwrap()
        .unwrap();
    let cancelled = matches!(control, PendingParentControl::Cancel);
    let failed_status = if cancelled {
        TaskStatus::Cancelled
    } else {
        TaskStatus::Failed
    };
    let current = store
        .current_goal_for_session(&session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.status, failed_status);
    assert_eq!(current.id, projection.task_id);
    let goal = store.get_goal_task(&current.id).await.unwrap().unwrap();
    assert_eq!(goal.accounting_state, GoalAccountingState::OutcomeUnknown);
    assert!(goal.pending_call_id.is_none());
    assert_eq!(
        store
            .terminal_reason_for_session_goal(&current.id, &session_id)
            .await
            .unwrap()
            .as_deref(),
        if cancelled {
            None
        } else {
            Some("accounting_outcome_unknown")
        }
    );
    if matches!(control, PendingParentControl::PauseNow) {
        let Some(GoalResponse::Terminal(projection)) = late else {
            panic!("pause-now sole drainer must return the actual terminal response");
        };
        assert_eq!(projection.status, TaskStatus::Failed);
    }
    assert_eq!(
        *events.lock().unwrap(),
        if cancelled {
            vec!["host_error"]
        } else {
            vec!["host_error", "failure_notice"]
        }
    );
    assert_eq!(
        driver.acquires.load(Ordering::SeqCst),
        if cancelled || matches!(control, PendingParentControl::None) {
            1
        } else {
            2
        }
    );
}

macro_rules! pending_parent_control_case {
    ($matrix:ident, $zerocode:ident, $control:ident) => {
        #[tokio::test]
        async fn $matrix() {
            assert_pending_parent_control(matrix_ingress(), PendingParentControl::$control).await;
        }
        #[tokio::test]
        async fn $zerocode() {
            assert_pending_parent_control(zerocode_ingress("main"), PendingParentControl::$control)
                .await;
        }
    };
}

pending_parent_control_case!(
    pending_parent_pause_now,
    pending_parent_zerocode_pause_now,
    PauseNow
);
pending_parent_control_case!(
    pending_parent_restart,
    pending_parent_zerocode_restart,
    Restart
);
pending_parent_control_case!(
    pending_parent_external_cancel,
    pending_parent_zerocode_external_cancel,
    ExternalCancellation
);
pending_parent_control_case!(
    pending_parent_cancel,
    pending_parent_zerocode_cancel,
    Cancel
);
pending_parent_control_case!(
    pending_parent_unfenced_failure,
    pending_parent_zerocode_unfenced_failure,
    None
);

async fn assert_public_run_preserves_original_errors(ingress: GoalIngressContext) {
    for (point, expected, transition_error) in [
        (
            OriginalFailurePoint::History,
            "distinctive original execution failure",
            false,
        ),
        (
            OriginalFailurePoint::Acquisition,
            "acquire Goal session execution lease: distinctive original execution failure",
            false,
        ),
        (
            OriginalFailurePoint::HostParent,
            "Goal parent operation failed: distinctive original execution failure",
            false,
        ),
        (
            OriginalFailurePoint::HostVerifier,
            "Goal verifier operation failed: distinctive original execution failure",
            false,
        ),
        (
            OriginalFailurePoint::HostCandidate,
            "distinctive original execution failure",
            false,
        ),
        (
            OriginalFailurePoint::HostParentTransition,
            "distinctive original Goal transition failure: Goal parent operation failed: distinctive original execution failure",
            true,
        ),
        (
            OriginalFailurePoint::HostVerifierTransition,
            "distinctive original Goal transition failure: Goal verifier operation failed: distinctive original execution failure",
            true,
        ),
        (
            OriginalFailurePoint::CandidateTransition,
            "distinctive original Goal transition failure: distinctive original execution failure",
            true,
        ),
        (
            OriginalFailurePoint::AccountingVerdict,
            MISSING_SETTLEMENT_ERROR,
            false,
        ),
        (
            OriginalFailurePoint::CancelledParent,
            "Goal failure lost its execution fence: Goal parent operation failed: distinctive original execution failure",
            false,
        ),
    ] {
        let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
        let registry: Arc<dyn GoalTaskRegistry> = match point.transition_fault() {
            Some(reason) => Arc::new(FinishFaultRegistry::new(
                Arc::clone(&store),
                reason,
                None,
                None,
            )),
            None => store.clone(),
        };
        let runtime = GoalRuntime::new(Arc::clone(&registry));
        let live = LiveConfig::new(valid_goal_config(true));
        let settings_source = GoalHostSettingsSource::new(live.handle(), 42, "test-boot").unwrap();
        let snapshot = live.handle().snapshot();
        let settings = host_settings(&snapshot);
        let events = Arc::new(Mutex::new(Vec::new()));
        let parent_gate = matches!(point, OriginalFailurePoint::CancelledParent)
            .then(|| Arc::new(OriginalParentGate::default()));
        let driver = Arc::new(OriginalErrorDriver {
            binding: GoalSessionBinding::new(ingress.session_key().clone()),
            point,
            acquires: AtomicUsize::new(0),
            events: Arc::clone(&events),
            published: Arc::new(Notify::new()),
            store: Arc::clone(&store),
            parent_gate: parent_gate.clone(),
            counts: Arc::new(OriginalOperationCounts::default()),
        });
        let request = runtime
            .submit(
                &settings,
                ingress.clone(),
                driver.clone(),
                GoalCommand::Start {
                    paused: false,
                    budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                    objective: "finish the admitted task".into(),
                },
            )
            .await
            .unwrap()
            .into_parts()
            .1
            .unwrap();
        let directory = TempDir::new().unwrap();
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig {
                    enabled: false,
                    ..Default::default()
                },
                directory.path(),
            )
            .unwrap(),
        );
        let prices = if matches!(point, OriginalFailurePoint::AccountingVerdict) {
            std::collections::HashMap::from([(
                "configured".into(),
                std::collections::HashMap::from([
                    ("model.input".into(), 1.0),
                    ("model.output".into(), 2.0),
                    ("model.cached_input".into(), 0.5),
                    ("model.cache_write".into(), 1.5),
                ]),
            )])
        } else {
            std::collections::HashMap::new()
        };
        let engine = runtime.execution_engine(Arc::new(
            RuntimeGoalOperationAccountingFactory::new(
                registry,
                tracker,
                "main",
                Arc::new(ModelProviderGoalUsagePricer::new(Arc::new(prices))),
            )
            .unwrap(),
        ));
        let scope = request.scope().clone();
        let run = engine.run(&settings_source, request, GoalParentTurnCheckpoint::new());
        let result = if let Some(gate) = parent_gate {
            timeout(Duration::from_secs(5), async {
                let (result, ()) = tokio::join!(run, async {
                    gate.observed.notified().await;
                    assert_eq!(
                        store
                            .finish_session_goal(
                                scope.task_id(),
                                scope.session_id(),
                                scope.execution_epoch(),
                                TaskStatus::Cancelled,
                                Some("operator_cancel".into()),
                            )
                            .await
                            .unwrap(),
                        GoalTransitionResult::Applied
                    );
                    gate.released.notify_one();
                });
                result
            })
            .await
            .expect("public run must preserve the original through the winning cancel fence")
        } else {
            run.await
        };
        let error = result.unwrap_err();
        assert_eq!(format!("{error:#}"), expected);
        assert!(error.downcast_ref::<OriginalTransitionFailure>().is_none());
        assert!(error.downcast_ref::<WorkerTransitionFailure>().is_none());
        let missing = matches!(point, OriginalFailurePoint::AccountingVerdict);
        assert_eq!(
            error.downcast_ref::<OriginalExecutionFailure>().is_some(),
            !missing
        );
        if missing {
            let failure = error.downcast_ref::<GoalAccountingFailure>().unwrap();
            assert_eq!(failure.accounting_state(), GoalAccountingState::Missing);
            assert!(!failure.has_pending_operation());
        }
        assert_eq!(
            format!("{error:#}")
                .matches("distinctive original execution failure")
                .count(),
            usize::from(!missing)
        );
        assert_eq!(
            format!("{error:#}")
                .matches("distinctive original Goal transition failure")
                .count(),
            usize::from(transition_error)
        );
        assert_eq!(driver.acquires.load(Ordering::SeqCst), 1);
        let expected_events = if matches!(
            point,
            OriginalFailurePoint::History
                | OriginalFailurePoint::Acquisition
                | OriginalFailurePoint::HostCandidate
                | OriginalFailurePoint::CandidateTransition
        ) {
            Vec::new()
        } else {
            vec!["host_error"]
        };
        assert_eq!(
            *events.lock().unwrap(),
            expected_events,
            "the public run path must not acquire a supervisor publication latch"
        );
    }
}

#[tokio::test]
async fn original_public_run_keeps_error_identity_and_completion_text() {
    assert_public_run_preserves_original_errors(matrix_ingress()).await;
}

#[tokio::test]
async fn original_zerocode_public_run_keeps_error_identity_and_completion_text() {
    assert_public_run_preserves_original_errors(zerocode_ingress("main")).await;
}

struct LaunchRebindFailureDriver {
    inner: Arc<RecordingDriver>,
    refuse_bind: AtomicBool,
    notices: Arc<Mutex<Vec<zeroclaw_goal::GoalExecutionNotice>>>,
    parent_calls: Arc<AtomicUsize>,
}

struct LaunchRebindFailureLease {
    inner: RecordingExecutionLease,
    notices: Arc<Mutex<Vec<zeroclaw_goal::GoalExecutionNotice>>>,
    parent_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl GoalSessionExecutionLease for LaunchRebindFailureLease {
    async fn checkpoint_refused_parent_turn(
        &mut self,
        _scope: &zeroclaw_goal::GoalExecutionScope,
    ) -> anyhow::Result<()> {
        anyhow::bail!("fixture does not own a refused parent checkpoint")
    }

    fn session_key(&self) -> &GoalSessionKey {
        self.inner.session_key()
    }

    async fn canonical_history(
        &mut self,
        input: &zeroclaw_goal::control::GoalParentTurnInput,
    ) -> anyhow::Result<Vec<zeroclaw_api::model_provider::ChatMessage>> {
        self.inner.canonical_history(input).await
    }

    async fn run_parent_turn(
        &mut self,
        operation: &GoalOperationScope,
        turn: GoalParentTurn,
    ) -> anyhow::Result<GoalParentTurnResult> {
        self.parent_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.run_parent_turn(operation, turn).await
    }

    async fn run_verifier(
        &mut self,
        operation: &GoalOperationScope,
        turn: GoalVerifierTurn,
    ) -> anyhow::Result<GoalVerifierResult> {
        self.inner.run_verifier(operation, turn).await
    }

    async fn append_parent_candidate(&mut self, candidate: String) -> anyhow::Result<()> {
        self.inner.append_parent_candidate(candidate).await
    }

    async fn publish_goal_notice(
        &mut self,
        notice: zeroclaw_goal::GoalExecutionNotice,
    ) -> anyhow::Result<()> {
        self.notices.lock().unwrap().push(notice);
        Ok(())
    }
}

#[async_trait]
impl GoalSessionDriver for LaunchRebindFailureDriver {
    fn session_key(&self) -> &GoalSessionKey {
        self.inner.session_key()
    }

    async fn bind(&self, ingress: &GoalIngressContext) -> anyhow::Result<GoalSessionLease> {
        if self.refuse_bind.load(Ordering::SeqCst) {
            anyhow::bail!("session binding revoked after acknowledgement");
        }
        self.inner.bind(ingress).await
    }

    async fn acquire_execution(
        &self,
        _ingress: &GoalIngressContext,
        _scope: &GoalExecutionScope,
        _checkpoint: &GoalParentTurnCheckpoint,
    ) -> anyhow::Result<Box<dyn GoalSessionExecutionLease>> {
        self.inner.execution_acquires.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(LaunchRebindFailureLease {
            inner: RecordingExecutionLease {
                session_key: self.inner.session_key().clone(),
                delivered: Arc::new(AtomicUsize::new(0)),
            },
            notices: Arc::clone(&self.notices),
            parent_calls: Arc::clone(&self.parent_calls),
        }))
    }
}

struct RecordingExecutionLease {
    session_key: GoalSessionKey,
    delivered: Arc<AtomicUsize>,
}

#[async_trait]
impl GoalSessionExecutionLease for RecordingExecutionLease {
    fn session_key(&self) -> &GoalSessionKey {
        &self.session_key
    }

    async fn canonical_history(
        &mut self,
        _input: &zeroclaw_goal::control::GoalParentTurnInput,
    ) -> anyhow::Result<Vec<zeroclaw_api::model_provider::ChatMessage>> {
        Ok(Vec::new())
    }

    async fn run_parent_turn(
        &mut self,
        _scope: &GoalOperationScope,
        turn: GoalParentTurn,
    ) -> anyhow::Result<GoalParentTurnResult> {
        Ok(GoalParentTurnResult::from_continuation_prefix(
            format!("parent:{}", turn.objective),
            turn.working_history,
        ))
    }

    async fn checkpoint_refused_parent_turn(
        &mut self,
        _scope: &GoalExecutionScope,
    ) -> anyhow::Result<()> {
        anyhow::bail!("recording fixture does not execute tool turns")
    }

    async fn run_verifier(
        &mut self,
        _scope: &GoalOperationScope,
        turn: GoalVerifierTurn,
    ) -> anyhow::Result<GoalVerifierResult> {
        Ok(GoalVerifierResult {
            response: format!("verifier:{}", turn.candidate),
            attribution: None,
        })
    }

    async fn append_parent_candidate(&mut self, _candidate: String) -> anyhow::Result<()> {
        self.delivered.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn publish_goal_notice(
        &mut self,
        _notice: zeroclaw_goal::GoalExecutionNotice,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

struct UnpairedParentErrorExecutionDriver {
    binding: GoalSessionBinding,
    settle_batch: bool,
}

struct UnpairedParentErrorExecutionLease {
    session_key: GoalSessionKey,
    settle_batch: bool,
}

#[async_trait]
impl GoalSessionExecutionLease for UnpairedParentErrorExecutionLease {
    async fn checkpoint_refused_parent_turn(
        &mut self,
        _scope: &zeroclaw_goal::GoalExecutionScope,
    ) -> anyhow::Result<()> {
        anyhow::bail!("fixture does not own a refused parent checkpoint")
    }

    fn session_key(&self) -> &GoalSessionKey {
        &self.session_key
    }

    async fn canonical_history(
        &mut self,
        _input: &zeroclaw_goal::control::GoalParentTurnInput,
    ) -> anyhow::Result<Vec<zeroclaw_api::model_provider::ChatMessage>> {
        Ok(Vec::new())
    }

    async fn run_parent_turn(
        &mut self,
        _scope: &GoalOperationScope,
        _turn: GoalParentTurn,
    ) -> anyhow::Result<GoalParentTurnResult> {
        assert!(zeroclaw_goal::child_fence::is_goal_scoped());
        let _child_guard = zeroclaw_goal::child_fence::admit_goal_child()
            .await?
            .expect("the shared Goal executor must admit a foreground child");
        let batch = zeroclaw_goal::tool_pairing::admit_goal_tool_batch(1)
            .await?
            .expect("the shared Goal executor must install a durable tool marker");
        if self.settle_batch {
            batch.settle()?;
        } else {
            drop(batch);
        }
        anyhow::bail!("synthetic provider failure: quota exhausted")
    }

    async fn run_verifier(
        &mut self,
        _scope: &GoalOperationScope,
        _turn: GoalVerifierTurn,
    ) -> anyhow::Result<GoalVerifierResult> {
        anyhow::bail!("verifier must not run after the parent error")
    }

    async fn append_parent_candidate(&mut self, _candidate: String) -> anyhow::Result<()> {
        Ok(())
    }

    async fn publish_goal_notice(
        &mut self,
        _notice: zeroclaw_goal::GoalExecutionNotice,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

#[async_trait]
impl GoalSessionDriver for UnpairedParentErrorExecutionDriver {
    fn session_key(&self) -> &GoalSessionKey {
        self.binding.session_key()
    }

    async fn bind(&self, _ingress: &GoalIngressContext) -> anyhow::Result<GoalSessionLease> {
        Ok(GoalSessionLease::new(self.binding.clone(), ()))
    }

    async fn acquire_execution(
        &self,
        _ingress: &GoalIngressContext,
        _scope: &GoalExecutionScope,
        _checkpoint: &GoalParentTurnCheckpoint,
    ) -> anyhow::Result<Box<dyn GoalSessionExecutionLease>> {
        Ok(Box::new(UnpairedParentErrorExecutionLease {
            session_key: self.binding.session_key().clone(),
            settle_batch: self.settle_batch,
        }))
    }
}

struct ExecutionDriver {
    binding: GoalSessionBinding,
    execution_acquires: AtomicUsize,
    delivered: Arc<AtomicUsize>,
}

struct TranscriptExecutionLease {
    session_key: GoalSessionKey,
    delivered_candidates: Arc<Mutex<Vec<String>>>,
    verifier_calls: Arc<AtomicUsize>,
    continue_once: bool,
    parent_histories: Arc<Mutex<Vec<Vec<zeroclaw_api::model_provider::ChatMessage>>>>,
    parent_turn_kinds: Arc<Mutex<Vec<GoalParentTurnKind>>>,
}

#[async_trait]
impl GoalSessionExecutionLease for TranscriptExecutionLease {
    async fn checkpoint_refused_parent_turn(
        &mut self,
        _scope: &zeroclaw_goal::GoalExecutionScope,
    ) -> anyhow::Result<()> {
        anyhow::bail!("fixture does not own a refused parent checkpoint")
    }

    fn session_key(&self) -> &GoalSessionKey {
        &self.session_key
    }

    async fn canonical_history(
        &mut self,
        _input: &zeroclaw_goal::control::GoalParentTurnInput,
    ) -> anyhow::Result<Vec<zeroclaw_api::model_provider::ChatMessage>> {
        Ok(Vec::new())
    }

    async fn run_parent_turn(
        &mut self,
        _operation: &GoalOperationScope,
        turn: GoalParentTurn,
    ) -> anyhow::Result<GoalParentTurnResult> {
        self.parent_histories
            .lock()
            .unwrap()
            .push(turn.working_history.clone());
        self.parent_turn_kinds.lock().unwrap().push(turn.kind);
        let candidate = format!("parent:{}", turn.objective);
        let mut completed_history = turn.working_history;
        completed_history.push(zeroclaw_api::model_provider::ChatMessage::assistant(
            candidate.clone(),
        ));
        GoalParentTurnResult::from_completed_agent_turn(candidate, completed_history)
    }

    async fn run_verifier(
        &mut self,
        _operation: &GoalOperationScope,
        turn: GoalVerifierTurn,
    ) -> anyhow::Result<GoalVerifierResult> {
        self.verifier_calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(turn.objective, "finish the task");
        if self.continue_once {
            self.continue_once = false;
            Ok(GoalVerifierResult {
                response:
                    r#"{"decision":"continue","reason":"add the missing detail","blockers":[]}"#
                        .to_owned(),
                attribution: None,
            })
        } else {
            Ok(GoalVerifierResult {
                response: r#"{"decision":"complete","reason":"candidate satisfies the objective","blockers":[]}"#
                    .to_owned(),
                attribution: None,
            })
        }
    }

    async fn append_parent_candidate(&mut self, candidate: String) -> anyhow::Result<()> {
        self.delivered_candidates.lock().unwrap().push(candidate);
        Ok(())
    }

    async fn publish_goal_notice(
        &mut self,
        _notice: zeroclaw_goal::GoalExecutionNotice,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

struct TranscriptExecutionDriver {
    binding: GoalSessionBinding,
    delivered_candidates: Arc<Mutex<Vec<String>>>,
    verifier_calls: Arc<AtomicUsize>,
    parent_histories: Arc<Mutex<Vec<Vec<zeroclaw_api::model_provider::ChatMessage>>>>,
    parent_turn_kinds: Arc<Mutex<Vec<GoalParentTurnKind>>>,
}

#[async_trait]
impl GoalSessionDriver for TranscriptExecutionDriver {
    fn session_key(&self) -> &GoalSessionKey {
        self.binding.session_key()
    }

    async fn bind(&self, _ingress: &GoalIngressContext) -> anyhow::Result<GoalSessionLease> {
        Ok(GoalSessionLease::new(self.binding.clone(), ()))
    }

    async fn acquire_execution(
        &self,
        _ingress: &GoalIngressContext,
        _scope: &GoalExecutionScope,
        _checkpoint: &GoalParentTurnCheckpoint,
    ) -> anyhow::Result<Box<dyn GoalSessionExecutionLease>> {
        Ok(Box::new(TranscriptExecutionLease {
            session_key: self.binding.session_key().clone(),
            delivered_candidates: Arc::clone(&self.delivered_candidates),
            verifier_calls: Arc::clone(&self.verifier_calls),
            continue_once: true,
            parent_histories: Arc::clone(&self.parent_histories),
            parent_turn_kinds: Arc::clone(&self.parent_turn_kinds),
        }))
    }
}

struct PausingExecutionLease {
    session_key: GoalSessionKey,
    parent_started: Arc<Notify>,
    release_parent: Arc<Notify>,
    verifier_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl GoalSessionExecutionLease for PausingExecutionLease {
    fn session_key(&self) -> &GoalSessionKey {
        &self.session_key
    }

    async fn canonical_history(
        &mut self,
        _input: &zeroclaw_goal::control::GoalParentTurnInput,
    ) -> anyhow::Result<Vec<zeroclaw_api::model_provider::ChatMessage>> {
        Ok(Vec::new())
    }

    async fn run_parent_turn(
        &mut self,
        _operation: &GoalOperationScope,
        _turn: GoalParentTurn,
    ) -> anyhow::Result<GoalParentTurnResult> {
        self.parent_started.notify_one();
        self.release_parent.notified().await;
        Ok(GoalParentTurnResult::from_continuation_prefix(
            "candidate that settled before pause".to_owned(),
            Vec::new(),
        ))
    }

    async fn checkpoint_refused_parent_turn(
        &mut self,
        _scope: &GoalExecutionScope,
    ) -> anyhow::Result<()> {
        anyhow::bail!("pause fixture does not exercise spend refusals")
    }

    async fn run_verifier(
        &mut self,
        _operation: &GoalOperationScope,
        _turn: GoalVerifierTurn,
    ) -> anyhow::Result<GoalVerifierResult> {
        self.verifier_calls.fetch_add(1, Ordering::SeqCst);
        Ok(GoalVerifierResult {
            response: r#"{"decision":"complete","reason":"done","blockers":[]}"#.to_owned(),
            attribution: None,
        })
    }

    async fn append_parent_candidate(&mut self, _candidate: String) -> anyhow::Result<()> {
        Ok(())
    }

    async fn publish_goal_notice(
        &mut self,
        _notice: zeroclaw_goal::GoalExecutionNotice,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

struct PausingExecutionDriver {
    binding: GoalSessionBinding,
    execution_acquires: AtomicUsize,
    parent_started: Arc<Notify>,
    release_parent: Arc<Notify>,
    verifier_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl GoalSessionDriver for PausingExecutionDriver {
    fn session_key(&self) -> &GoalSessionKey {
        self.binding.session_key()
    }

    async fn bind(&self, _ingress: &GoalIngressContext) -> anyhow::Result<GoalSessionLease> {
        Ok(GoalSessionLease::new(self.binding.clone(), ()))
    }

    async fn acquire_execution(
        &self,
        _ingress: &GoalIngressContext,
        _scope: &GoalExecutionScope,
        _checkpoint: &GoalParentTurnCheckpoint,
    ) -> anyhow::Result<Box<dyn GoalSessionExecutionLease>> {
        self.execution_acquires.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(PausingExecutionLease {
            session_key: self.binding.session_key().clone(),
            parent_started: Arc::clone(&self.parent_started),
            release_parent: Arc::clone(&self.release_parent),
            verifier_calls: Arc::clone(&self.verifier_calls),
        }))
    }
}

const INVALID_LIVE_VERIFIER_ERROR: &str = "Goal configuration does not admit execution: [dangling_reference] goal.verifier.model_provider has no matching configured providers.models entry (goal.verifier.model_provider)";

// Observe the concrete pausing fixture without treating publication custody as
// execution. The failed task's lease must never enter any execution method.
struct LiveConfigObservingDriver {
    inner: Arc<PausingExecutionDriver>,
    store: Arc<SqliteTaskStore>,
    acquisitions: Mutex<Vec<(String, i64, TaskStatus)>>,
    calls: Arc<OriginalOperationCounts>,
    events: Arc<Mutex<Vec<&'static str>>>,
    published: Arc<Notify>,
}

struct LiveConfigObservingLease {
    inner: Box<dyn GoalSessionExecutionLease>,
    publication_only: bool,
    calls: Arc<OriginalOperationCounts>,
    events: Arc<Mutex<Vec<&'static str>>>,
    published: Arc<Notify>,
}

#[async_trait]
impl GoalSessionDriver for LiveConfigObservingDriver {
    fn session_key(&self) -> &GoalSessionKey {
        self.inner.session_key()
    }

    async fn bind(&self, ingress: &GoalIngressContext) -> anyhow::Result<GoalSessionLease> {
        self.inner.bind(ingress).await
    }

    async fn acquire_execution(
        &self,
        ingress: &GoalIngressContext,
        scope: &GoalExecutionScope,
        checkpoint: &GoalParentTurnCheckpoint,
    ) -> anyhow::Result<Box<dyn GoalSessionExecutionLease>> {
        let task = self
            .store
            .current_goal_for_session(scope.session_id())
            .await?
            .unwrap();
        assert_eq!(task.id, scope.task_id());
        assert!(matches!(
            task.status,
            TaskStatus::Failed | TaskStatus::Running
        ));
        let publication_only = task.status == TaskStatus::Failed;
        assert_eq!(
            task.execution_epoch,
            scope.execution_epoch() + i64::from(publication_only)
        );
        self.acquisitions
            .lock()
            .unwrap()
            .push((task.id, scope.execution_epoch(), task.status));
        Ok(Box::new(LiveConfigObservingLease {
            inner: self
                .inner
                .acquire_execution(ingress, scope, checkpoint)
                .await?,
            publication_only,
            calls: Arc::clone(&self.calls),
            events: Arc::clone(&self.events),
            published: Arc::clone(&self.published),
        }))
    }
}

#[async_trait]
impl GoalSessionExecutionLease for LiveConfigObservingLease {
    async fn checkpoint_refused_parent_turn(
        &mut self,
        _scope: &zeroclaw_goal::GoalExecutionScope,
    ) -> anyhow::Result<()> {
        anyhow::bail!("fixture does not own a refused parent checkpoint")
    }

    fn session_key(&self) -> &GoalSessionKey {
        self.inner.session_key()
    }

    async fn canonical_history(
        &mut self,
        input: &zeroclaw_goal::control::GoalParentTurnInput,
    ) -> anyhow::Result<Vec<ChatMessage>> {
        assert!(!self.publication_only);
        self.calls.history.fetch_add(1, Ordering::SeqCst);
        self.inner.canonical_history(input).await
    }

    async fn append_resume_response(&mut self, response: String) -> anyhow::Result<()> {
        assert!(!self.publication_only);
        self.inner.append_resume_response(response).await
    }

    async fn run_parent_turn(
        &mut self,
        operation: &GoalOperationScope,
        turn: GoalParentTurn,
    ) -> anyhow::Result<GoalParentTurnResult> {
        assert!(!self.publication_only);
        self.calls.parent.fetch_add(1, Ordering::SeqCst);
        self.inner.run_parent_turn(operation, turn).await
    }

    async fn append_parent_candidate(&mut self, candidate: String) -> anyhow::Result<()> {
        assert!(!self.publication_only);
        self.calls.append.fetch_add(1, Ordering::SeqCst);
        self.inner.append_parent_candidate(candidate).await
    }

    async fn run_verifier(
        &mut self,
        operation: &GoalOperationScope,
        turn: GoalVerifierTurn,
    ) -> anyhow::Result<GoalVerifierResult> {
        assert!(!self.publication_only);
        self.calls.verifier.fetch_add(1, Ordering::SeqCst);
        self.inner.run_verifier(operation, turn).await
    }

    async fn publish_goal_core_error(&mut self, error: &anyhow::Error) -> anyhow::Result<()> {
        assert!(self.publication_only);
        let native = error.downcast_ref::<ConfigApiError>().unwrap();
        assert_eq!(native.code, ConfigApiCode::DanglingReference);
        assert_eq!(native.path.as_deref(), Some("goal.verifier.model_provider"));
        assert_eq!(native.op_index, None);
        assert_eq!(
            native.message,
            "goal.verifier.model_provider has no matching configured providers.models entry"
        );
        assert_eq!(format!("{error:#}"), INVALID_LIVE_VERIFIER_ERROR);
        assert_eq!(*self.events.lock().unwrap(), Vec::<&str>::new());
        self.events.lock().unwrap().push("original_config_error");
        Ok(())
    }

    async fn publish_goal_notice(
        &mut self,
        notice: zeroclaw_goal::GoalExecutionNotice,
    ) -> anyhow::Result<()> {
        assert!(self.publication_only);
        assert_eq!(
            notice,
            zeroclaw_goal::GoalExecutionNotice::Failed(
                zeroclaw_goal::GoalFailureReason::ExecutorFailed
            )
        );
        assert_eq!(*self.events.lock().unwrap(), vec!["original_config_error"]);
        self.events.lock().unwrap().push("failure_notice");
        self.published.notify_one();
        Ok(())
    }
}

struct UserInputExecutionDriver {
    binding: GoalSessionBinding,
    events: Arc<Mutex<Vec<&'static str>>>,
    candidates: Arc<Mutex<Vec<String>>>,
}

struct UserInputExecutionLease {
    session_key: GoalSessionKey,
    events: Arc<Mutex<Vec<&'static str>>>,
    candidates: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl GoalSessionExecutionLease for UserInputExecutionLease {
    fn session_key(&self) -> &GoalSessionKey {
        &self.session_key
    }

    async fn canonical_history(
        &mut self,
        _input: &zeroclaw_goal::control::GoalParentTurnInput,
    ) -> anyhow::Result<Vec<zeroclaw_api::model_provider::ChatMessage>> {
        Ok(Vec::new())
    }

    async fn run_parent_turn(
        &mut self,
        _scope: &GoalOperationScope,
        _turn: GoalParentTurn,
    ) -> anyhow::Result<GoalParentTurnResult> {
        self.events.lock().unwrap().push("parent");
        Ok(GoalParentTurnResult::from_continuation_prefix(
            "Which option should I use?".to_owned(),
            Vec::new(),
        ))
    }

    async fn checkpoint_refused_parent_turn(
        &mut self,
        _scope: &GoalExecutionScope,
    ) -> anyhow::Result<()> {
        anyhow::bail!("user-input fixture does not exercise spend refusals")
    }

    async fn run_verifier(
        &mut self,
        _scope: &GoalOperationScope,
        _turn: GoalVerifierTurn,
    ) -> anyhow::Result<GoalVerifierResult> {
        self.events.lock().unwrap().push("verifier");
        Ok(GoalVerifierResult {
            response: r#"{"decision":"blocked","reason":"A user choice is required","blockers":[{"kind":"needs_user_input","message":"Which option should I use?"}]}"#.to_owned(),
            attribution: None,
        })
    }

    async fn append_parent_candidate(&mut self, candidate: String) -> anyhow::Result<()> {
        self.events.lock().unwrap().push("candidate");
        self.candidates.lock().unwrap().push(candidate);
        Ok(())
    }

    async fn publish_goal_notice(
        &mut self,
        notice: zeroclaw_goal::GoalExecutionNotice,
    ) -> anyhow::Result<()> {
        if matches!(
            notice,
            zeroclaw_goal::GoalExecutionNotice::PausedForBlocker { .. }
        ) {
            self.events.lock().unwrap().push("paused");
        }
        Ok(())
    }
}

#[async_trait]
impl GoalSessionDriver for UserInputExecutionDriver {
    fn session_key(&self) -> &GoalSessionKey {
        self.binding.session_key()
    }

    async fn bind(&self, _ingress: &GoalIngressContext) -> anyhow::Result<GoalSessionLease> {
        Ok(GoalSessionLease::new(self.binding.clone(), ()))
    }

    async fn acquire_execution(
        &self,
        _ingress: &GoalIngressContext,
        _scope: &GoalExecutionScope,
        _checkpoint: &GoalParentTurnCheckpoint,
    ) -> anyhow::Result<Box<dyn GoalSessionExecutionLease>> {
        Ok(Box::new(UserInputExecutionLease {
            session_key: self.binding.session_key().clone(),
            events: Arc::clone(&self.events),
            candidates: Arc::clone(&self.candidates),
        }))
    }
}

#[async_trait]
impl GoalSessionDriver for ExecutionDriver {
    fn session_key(&self) -> &GoalSessionKey {
        self.binding.session_key()
    }

    async fn bind(&self, _ingress: &GoalIngressContext) -> anyhow::Result<GoalSessionLease> {
        Ok(GoalSessionLease::new(self.binding.clone(), ()))
    }

    async fn acquire_execution(
        &self,
        _ingress: &GoalIngressContext,
        _scope: &GoalExecutionScope,
        _checkpoint: &GoalParentTurnCheckpoint,
    ) -> anyhow::Result<Box<dyn GoalSessionExecutionLease>> {
        self.execution_acquires.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(RecordingExecutionLease {
            session_key: self.binding.session_key().clone(),
            delivered: self.delivered.clone(),
        }))
    }
}

struct WrongExecutionLeaseDriver {
    binding: GoalSessionBinding,
    returned_session_key: GoalSessionKey,
    execution_acquires: AtomicUsize,
}

#[async_trait]
impl GoalSessionDriver for WrongExecutionLeaseDriver {
    fn session_key(&self) -> &GoalSessionKey {
        self.binding.session_key()
    }

    async fn bind(&self, _ingress: &GoalIngressContext) -> anyhow::Result<GoalSessionLease> {
        Ok(GoalSessionLease::new(self.binding.clone(), ()))
    }

    async fn acquire_execution(
        &self,
        _ingress: &GoalIngressContext,
        _scope: &GoalExecutionScope,
        _checkpoint: &GoalParentTurnCheckpoint,
    ) -> anyhow::Result<Box<dyn GoalSessionExecutionLease>> {
        self.execution_acquires.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(RecordingExecutionLease {
            session_key: self.returned_session_key.clone(),
            delivered: Arc::new(AtomicUsize::new(0)),
        }))
    }
}

struct WrongBindingDriver {
    advertised: GoalSessionKey,
    returned_binding: GoalSessionBinding,
    binds: AtomicUsize,
}

#[async_trait]
impl GoalSessionDriver for WrongBindingDriver {
    fn session_key(&self) -> &GoalSessionKey {
        &self.advertised
    }

    async fn bind(&self, _ingress: &GoalIngressContext) -> anyhow::Result<GoalSessionLease> {
        self.binds.fetch_add(1, Ordering::SeqCst);
        Ok(GoalSessionLease::new(self.returned_binding.clone(), ()))
    }

    async fn acquire_execution(
        &self,
        _ingress: &GoalIngressContext,
        _scope: &GoalExecutionScope,
        _checkpoint: &GoalParentTurnCheckpoint,
    ) -> anyhow::Result<Box<dyn GoalSessionExecutionLease>> {
        anyhow::bail!("wrong binding driver has no execution lease")
    }
}

#[async_trait]
impl GoalSessionDriver for RecordingDriver {
    fn session_key(&self) -> &GoalSessionKey {
        self.binding.session_key()
    }

    async fn bind(&self, _ingress: &GoalIngressContext) -> anyhow::Result<GoalSessionLease> {
        self.binds.fetch_add(1, Ordering::SeqCst);
        Ok(GoalSessionLease::new(self.binding.clone(), ()))
    }

    async fn acquire_execution(
        &self,
        _ingress: &GoalIngressContext,
        _scope: &zeroclaw_goal::GoalExecutionScope,
        _checkpoint: &GoalParentTurnCheckpoint,
    ) -> anyhow::Result<Box<dyn zeroclaw_goal::GoalSessionExecutionLease>> {
        self.execution_acquires.fetch_add(1, Ordering::SeqCst);
        anyhow::bail!("recording driver has no execution lease")
    }
}

struct LeaseDriver {
    binding: GoalSessionBinding,
    available_for_reconnect: Arc<AtomicUsize>,
}

impl LeaseDriver {
    fn reconnect_is_allowed(&self) -> bool {
        self.available_for_reconnect.load(Ordering::SeqCst) == 1
    }

    fn acquire_reconnect_lease(&self) -> anyhow::Result<ReconnectLease> {
        if self
            .available_for_reconnect
            .compare_exchange(1, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            anyhow::bail!("session replacement is already in progress");
        }
        Ok(ReconnectLease {
            session_key: self.binding.session_key().clone(),
            available_for_reconnect: self.available_for_reconnect.clone(),
        })
    }
}

struct ReconnectLease {
    session_key: GoalSessionKey,
    available_for_reconnect: Arc<AtomicUsize>,
}

impl Drop for ReconnectLease {
    fn drop(&mut self) {
        self.available_for_reconnect.store(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl GoalSessionExecutionLease for ReconnectLease {
    fn session_key(&self) -> &GoalSessionKey {
        &self.session_key
    }

    async fn canonical_history(
        &mut self,
        _input: &zeroclaw_goal::control::GoalParentTurnInput,
    ) -> anyhow::Result<Vec<zeroclaw_api::model_provider::ChatMessage>> {
        Ok(Vec::new())
    }

    async fn run_parent_turn(
        &mut self,
        _operation: &GoalOperationScope,
        _turn: GoalParentTurn,
    ) -> anyhow::Result<GoalParentTurnResult> {
        anyhow::bail!("lease execution test does not run parent turns")
    }

    async fn checkpoint_refused_parent_turn(
        &mut self,
        _scope: &GoalExecutionScope,
    ) -> anyhow::Result<()> {
        anyhow::bail!("lease execution test does not run parent turns")
    }

    async fn run_verifier(
        &mut self,
        _operation: &GoalOperationScope,
        _turn: GoalVerifierTurn,
    ) -> anyhow::Result<GoalVerifierResult> {
        anyhow::bail!("lease execution test does not run verifier turns")
    }

    async fn append_parent_candidate(&mut self, _candidate: String) -> anyhow::Result<()> {
        anyhow::bail!("lease execution test does not deliver candidates")
    }

    async fn publish_goal_notice(
        &mut self,
        _notice: zeroclaw_goal::GoalExecutionNotice,
    ) -> anyhow::Result<()> {
        anyhow::bail!("lease execution test does not publish Goal notices")
    }
}

#[async_trait]
impl GoalSessionDriver for LeaseDriver {
    fn session_key(&self) -> &GoalSessionKey {
        self.binding.session_key()
    }

    async fn bind(&self, _ingress: &GoalIngressContext) -> anyhow::Result<GoalSessionLease> {
        Ok(GoalSessionLease::new(
            self.binding.clone(),
            self.acquire_reconnect_lease()?,
        ))
    }

    async fn acquire_execution(
        &self,
        _ingress: &GoalIngressContext,
        _scope: &zeroclaw_goal::GoalExecutionScope,
        _checkpoint: &GoalParentTurnCheckpoint,
    ) -> anyhow::Result<Box<dyn zeroclaw_goal::GoalSessionExecutionLease>> {
        Ok(Box::new(self.acquire_reconnect_lease()?))
    }
}

struct LeaseObservingRegistry {
    task: TaskRecord,
    goal: GoalTaskRecord,
    reconnect_available: Arc<AtomicUsize>,
    pause_observed: AtomicUsize,
    replacement_after_missing_goal: Option<TaskRecord>,
    missing_goal_observed: AtomicBool,
    task_after_goal_read: Option<TaskRecord>,
    goal_after_goal_read: Option<GoalTaskRecord>,
    goal_read_observed: AtomicBool,
    state_before_first_post_write_read: Option<(TaskRecord, GoalTaskRecord)>,
    mutation_applied: AtomicBool,
}

impl LeaseObservingRegistry {
    fn running_for(ingress: &GoalIngressContext, reconnect_available: Arc<AtomicUsize>) -> Self {
        let task_id = "goal-under-lease".to_owned();
        Self {
            task: TaskRecord {
                id: task_id.clone(),
                kind: zeroclaw_runtime::control_plane::TaskKind::Goal,
                agent: ingress.agent().to_owned(),
                status: TaskStatus::Running,
                owner_pid: 42,
                owner_boot_id: "test-boot".to_owned(),
                heartbeat_at: None,
                depth: 0,
                parent_id: None,
                originator_route: Some(ingress.route().to_owned()),
                originator_chain: Vec::new(),
                delivered: false,
                idem_key: None,
                principal_id: Some("@test-user:example.org".to_owned()),
                session_id: Some(ingress.session_key().durable_id()),
                execution_epoch: 1,
                started_at: "2026-09-02T00:00:00Z".to_owned(),
                finished_at: None,
            },
            goal: GoalTaskRecord {
                task_id,
                ..GoalTaskRecord::default()
            },
            reconnect_available,
            pause_observed: AtomicUsize::new(0),
            replacement_after_missing_goal: None,
            missing_goal_observed: AtomicBool::new(false),
            task_after_goal_read: None,
            goal_after_goal_read: None,
            goal_read_observed: AtomicBool::new(false),
            state_before_first_post_write_read: None,
            mutation_applied: AtomicBool::new(false),
        }
    }

    fn replaced_before_goal_read(ingress: &GoalIngressContext) -> Self {
        let reconnect_available = Arc::new(AtomicUsize::new(1));
        let mut registry = Self::running_for(ingress, reconnect_available);
        let mut replacement = registry.task.clone();
        replacement.id = "replacement-goal".to_owned();
        registry.replacement_after_missing_goal = Some(replacement);
        registry
    }

    fn paused_with_change_after_goal_read(
        ingress: &GoalIngressContext,
        changed_status: TaskStatus,
        changed_epoch: i64,
    ) -> Self {
        let mut registry = Self::running_for(ingress, Arc::new(AtomicUsize::new(1)));
        registry.task.status = TaskStatus::Paused;
        registry.goal.pause_reason = Some(GoalPauseReason::OperatorPaused);
        registry.goal.pause_description = Some("paused by operator".to_owned());
        let mut changed_task = registry.task.clone();
        changed_task.status = changed_status;
        changed_task.execution_epoch = changed_epoch;
        if changed_status == TaskStatus::Running {
            let mut resumed_goal = registry.goal.clone();
            resumed_goal.pause_reason = None;
            resumed_goal.pause_description = None;
            resumed_goal.blockers.clear();
            registry.goal_after_goal_read = Some(resumed_goal);
        }
        registry.task_after_goal_read = Some(changed_task);
        registry
    }

    fn assert_lease_is_held(&self) {
        assert_eq!(
            self.reconnect_available.load(Ordering::SeqCst),
            0,
            "the session lease must remain held during the durable transition"
        );
    }
}

#[async_trait]
impl GoalTaskRegistry for LeaseObservingRegistry {
    async fn begin_operation_dispatch(
        &self,
        _task_id: &str,
        _session_id: &str,
        _expected_epoch: i64,
        _pending_call_id: &str,
    ) -> anyhow::Result<Option<zeroclaw_goal::task::GoalDispatchStart>> {
        panic!("unexpected dispatch in lifecycle-only registry")
    }

    async fn latest_active_goal_for_agent(
        &self,
        _agent: &str,
    ) -> anyhow::Result<Option<TaskRecord>> {
        panic!("unexpected legacy agent lookup")
    }

    async fn latest_active_goal_for_context(
        &self,
        _agent: &str,
        _originator_route: Option<&str>,
        _principal_id: Option<&str>,
    ) -> anyhow::Result<Option<TaskRecord>> {
        panic!("unexpected legacy context lookup")
    }

    async fn latest_active_goal_id_for_context(
        &self,
        _agent: &str,
        _originator_route: Option<&str>,
        _principal_id: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        panic!("unexpected legacy context-id lookup")
    }

    async fn get_goal_task(&self, task_id: &str) -> anyhow::Result<Option<GoalTaskRecord>> {
        assert_eq!(task_id, self.task.id);
        if self.mutation_applied.load(Ordering::SeqCst)
            && let Some((_, goal)) = &self.state_before_first_post_write_read
        {
            return Ok(Some(goal.clone()));
        }
        if self.replacement_after_missing_goal.is_some() {
            self.missing_goal_observed.store(true, Ordering::SeqCst);
            return Ok(None);
        }
        self.goal_read_observed.store(true, Ordering::SeqCst);
        Ok(Some(
            self.goal_after_goal_read
                .as_ref()
                .cloned()
                .unwrap_or_else(|| self.goal.clone()),
        ))
    }

    async fn update_goal_limits(
        &self,
        _task_id: &str,
        _token_limit: Option<u64>,
        _cost_limit_usd: Option<f64>,
    ) -> anyhow::Result<()> {
        panic!("unexpected legacy limits update")
    }

    async fn update_goal_pause(
        &self,
        _task_id: &str,
        _pause: Option<GoalPauseState>,
    ) -> anyhow::Result<()> {
        panic!("unexpected legacy pause update")
    }

    async fn set_continuation_context(
        &self,
        _task_id: &str,
        _context: Option<TaskContinuationContext>,
    ) -> anyhow::Result<()> {
        panic!("unexpected continuation update")
    }

    async fn get_continuation_context(
        &self,
        _task_id: &str,
    ) -> anyhow::Result<Option<TaskContinuationContext>> {
        panic!("unexpected continuation lookup")
    }

    async fn current_goal_for_session(
        &self,
        session_id: &str,
    ) -> anyhow::Result<Option<TaskRecord>> {
        assert_eq!(self.task.session_id.as_deref(), Some(session_id));
        if self.mutation_applied.load(Ordering::SeqCst)
            && let Some((task, _)) = &self.state_before_first_post_write_read
        {
            return Ok(Some(task.clone()));
        }
        if self.pause_observed.load(Ordering::SeqCst) != 0 {
            let mut task = self.task.clone();
            task.status = TaskStatus::Paused;
            task.execution_epoch += 1;
            return Ok(Some(task));
        }
        Ok(Some(if self.goal_read_observed.load(Ordering::SeqCst) {
            self.task_after_goal_read
                .as_ref()
                .cloned()
                .unwrap_or_else(|| self.task.clone())
        } else {
            self.replacement_after_missing_goal
                .as_ref()
                .filter(|_| self.missing_goal_observed.load(Ordering::SeqCst))
                .cloned()
                .unwrap_or_else(|| self.task.clone())
        }))
    }

    async fn terminal_reason_for_session_goal(
        &self,
        task_id: &str,
        session_id: &str,
    ) -> anyhow::Result<Option<String>> {
        assert_eq!(task_id, self.task.id);
        assert_eq!(self.task.session_id.as_deref(), Some(session_id));
        Ok(None)
    }

    async fn create_or_replace_session_goal(
        &self,
        _task: TaskRecord,
        _goal: GoalTaskRecord,
    ) -> anyhow::Result<GoalTransitionResult> {
        panic!("unexpected create-or-replace")
    }

    async fn pause_session_goal(
        &self,
        task_id: &str,
        session_id: &str,
        expected_epoch: i64,
        _pause: GoalPauseState,
    ) -> anyhow::Result<GoalTransitionResult> {
        assert_eq!(task_id, self.task.id);
        assert_eq!(self.task.session_id.as_deref(), Some(session_id));
        assert_eq!(expected_epoch, self.task.execution_epoch);
        self.assert_lease_is_held();
        self.pause_observed.fetch_add(1, Ordering::SeqCst);
        Ok(GoalTransitionResult::Applied)
    }

    async fn resume_session_goal(
        &self,
        task_id: &str,
        session_id: &str,
        expected_epoch: i64,
        _owner_pid: u32,
        _owner_boot_id: &str,
    ) -> anyhow::Result<GoalTransitionResult> {
        assert_eq!(task_id, self.task.id);
        assert_eq!(self.task.session_id.as_deref(), Some(session_id));
        assert_eq!(expected_epoch, self.task.execution_epoch);
        assert_eq!(self.task.status, TaskStatus::Paused);
        assert!(self.state_before_first_post_write_read.is_some());
        self.mutation_applied.store(true, Ordering::SeqCst);
        Ok(GoalTransitionResult::Applied)
    }

    async fn finish_session_goal(
        &self,
        _task_id: &str,
        _session_id: &str,
        _expected_epoch: i64,
        _status: TaskStatus,
        _error: Option<String>,
    ) -> anyhow::Result<GoalTransitionResult> {
        panic!("unexpected finish")
    }

    async fn admit_pending_operation(
        &self,
        _task_id: &str,
        _session_id: &str,
        _expected_epoch: i64,
        _operation_id: &str,
    ) -> anyhow::Result<GoalTransitionResult> {
        panic!("unexpected operation admission")
    }

    async fn settle_pending_operation(
        &self,
        _task_id: &str,
        _session_id: &str,
        _admitted_epoch: i64,
        _operation_id: &str,
        _accounting_state: GoalAccountingState,
    ) -> anyhow::Result<GoalTransitionResult> {
        panic!("unexpected operation settlement")
    }

    async fn update_session_goal_limits(
        &self,
        task_id: &str,
        session_id: &str,
        expected_epoch: i64,
        token_limit: Option<u64>,
        cost_limit_usd: Option<f64>,
    ) -> anyhow::Result<GoalTransitionResult> {
        assert_eq!(task_id, self.task.id);
        assert_eq!(self.task.session_id.as_deref(), Some(session_id));
        assert_eq!(expected_epoch, self.task.execution_epoch);
        assert_eq!((token_limit, cost_limit_usd), (Some(100), Some(0.75)));
        assert!(self.state_before_first_post_write_read.is_some());
        self.mutation_applied.store(true, Ordering::SeqCst);
        Ok(GoalTransitionResult::Applied)
    }

    async fn delete_session_goal(
        &self,
        _task_id: &str,
        _session_id: &str,
        _expected_epoch: i64,
    ) -> anyhow::Result<GoalTransitionResult> {
        panic!("unexpected goal deletion")
    }
}

fn matrix_ingress() -> GoalIngressContext {
    GoalIngressContext::trusted(
        GoalSessionKey::matrix("matrix_room__room_example_org__test-user_example_org").unwrap(),
        "main",
        "matrix:primary:!room:example.org",
        GoalIngressPrincipal::Matrix {
            raw_mxid: "@test-user:example.org".into(),
        },
    )
    .unwrap()
}

fn zerocode_ingress(agent: &str) -> GoalIngressContext {
    GoalIngressContext::trusted(
        GoalSessionKey::zero_code("same-live-session").unwrap(),
        agent,
        "zerocode:same-live-session",
        GoalIngressPrincipal::ZeroCode {
            tui_id: "current-tui-connection".into(),
        },
    )
    .unwrap()
}

fn goal_config(enabled: bool, verifier: &str, limits: ConfigGoalBudgetLimits) -> Config {
    let mut config = Config {
        goal: GoalConfig {
            enabled,
            // A normalized `None` means explicitly unlimited in these legacy
            // fixtures, not an unconfigured default.
            default_token_limit: Some(limits.token_limit.unwrap_or(0)),
            default_cost_limit_usd: Some(limits.cost_limit_usd.unwrap_or(0.0)),
            include_channel_turn_context: true,
            verifier: zeroclaw_config::goal::GoalVerifierConfig {
                model_provider: ModelProviderRef::new(verifier),
                model: None,
            },
        },
        ..Default::default()
    };
    config.agents.insert(
        "main".to_owned(),
        AliasedAgentConfig {
            channels: vec!["matrix.primary".into()],
            ..Default::default()
        },
    );
    config.channels.matrix.insert(
        "primary".to_owned(),
        MatrixConfig {
            enabled: true,
            homeserver: "https://matrix.example.org".to_owned(),
            ..Default::default()
        },
    );
    config.providers.models.openai.insert(
        "default".to_owned(),
        OpenAIModelProviderConfig {
            base: zeroclaw_config::schema::ModelProviderConfig {
                model: Some("gpt-test".to_owned()),
                ..Default::default()
            },
        },
    );
    config
}

#[test]
fn goal_config_fixture_resolves_the_configured_openai_model() {
    let config = goal_config(
        true,
        "openai.default",
        ConfigGoalBudgetLimits {
            token_limit: Some(100),
            cost_limit_usd: Some(1.0),
        },
    );
    assert!(config.validate_goal_config().is_ok());
}

#[test]
fn goal_config_fixture_admits_only_configured_enabled_scopes() {
    use zeroclaw_goal::control::{
        GoalPolicyRevocation, GoalPolicySnapshot, classify_goal_ingress_policy,
    };

    let config = valid_goal_config(true);
    let classify = |config: &Config, ingress: &GoalIngressContext| {
        classify_goal_ingress_policy(&GoalPolicySnapshot::from_config(config), ingress).unwrap()
    };
    for ingress in [matrix_ingress(), zerocode_ingress("main")] {
        assert_eq!(classify(&config, &ingress), None);
        let mut missing = config.clone();
        missing.agents.remove("main");
        assert_eq!(
            classify(&missing, &ingress),
            Some(GoalPolicyRevocation::AgentUnavailable)
        );
        let mut disabled = config.clone();
        disabled.agents.get_mut("main").unwrap().enabled = false;
        assert_eq!(
            classify(&disabled, &ingress),
            Some(GoalPolicyRevocation::AgentUnavailable)
        );
        assert_eq!(
            classify(&valid_goal_config(false), &ingress),
            Some(GoalPolicyRevocation::GoalModeDisabled)
        );
    }
    let mut unbound = config.clone();
    unbound.agents.get_mut("main").unwrap().channels.clear();
    assert_eq!(
        classify(&unbound, &matrix_ingress()),
        Some(GoalPolicyRevocation::MatrixChannelUnavailable)
    );
    let mut disabled_channel = config;
    disabled_channel
        .channels
        .matrix
        .get_mut("primary")
        .unwrap()
        .enabled = false;
    assert_eq!(
        classify(&disabled_channel, &matrix_ingress()),
        Some(GoalPolicyRevocation::MatrixChannelUnavailable)
    );
}

#[test]
fn unset_enabled_defaults_do_not_prove_unlimited_budget() {
    let mut config = valid_goal_config(true);
    config.goal.default_token_limit = None;
    config.goal.default_cost_limit_usd = None;
    assert!(matches!(
        config.goal.default_budget().unwrap(),
        zeroclaw_config::goal::GoalDefaultBudget::Unconfigured
    ));
}

#[test]
fn explicitly_unlimited_enabled_config_retains_its_declaration_provenance() {
    let config = goal_config(
        true,
        "openai.default",
        ConfigGoalBudgetLimits {
            token_limit: Some(0),
            cost_limit_usd: Some(0.0),
        },
    );
    assert!(GoalHostSettings::from_config(&config, 42, "test-boot").is_ok());
}

fn valid_goal_config(enabled: bool) -> Config {
    goal_config(
        enabled,
        "openai.default",
        ConfigGoalBudgetLimits {
            token_limit: Some(100),
            cost_limit_usd: Some(1.0),
        },
    )
}

fn host_settings(config: &Config) -> GoalHostSettings<'_> {
    GoalHostSettings::from_config(config, 42, "test-boot").unwrap()
}

fn assert_admission_error(error: anyhow::Error, code: ConfigApiCode, path: &str) {
    assert_eq!(
        error.to_string(),
        "Goal configuration does not admit execution"
    );
    let structured = ConfigApiError::from_validation(error);
    assert_eq!(structured.code, code);
    assert_eq!(structured.path.as_deref(), Some(path));
}

#[tokio::test]
async fn host_rejects_missing_verifier_before_binding_start_or_resume() {
    let ingress = matrix_ingress();
    let driver = recording_driver(&ingress);
    let host = GoalExecutionHost::new();

    for verifier in ["", "   "] {
        let config = goal_config(
            true,
            verifier,
            ConfigGoalBudgetLimits {
                token_limit: Some(100),
                cost_limit_usd: Some(1.0),
            },
        );
        for command in [
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "finish the task".into(),
            },
            GoalCommand::Resume { response: None },
        ] {
            let error = host
                .submit(
                    &GoalHostSettings::from_config(&config, 42, "test-boot").unwrap(),
                    ingress.clone(),
                    driver.clone(),
                    command,
                )
                .await
                .unwrap_err();
            assert_admission_error(
                error,
                ConfigApiCode::RequiredFieldEmpty,
                "goal.verifier.model_provider",
            );
        }
    }

    assert_eq!(driver.binds.load(Ordering::SeqCst), 0);
    assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn host_rejects_malformed_and_dangling_verifiers_before_binding() {
    let ingress = matrix_ingress();
    let driver = recording_driver(&ingress);
    let host = GoalExecutionHost::new();
    for (verifier, code) in [
        ("openai.missing", ConfigApiCode::DanglingReference),
        ("unknownfamily.default", ConfigApiCode::DanglingReference),
        ("openai", ConfigApiCode::InvalidFormat),
        (".default", ConfigApiCode::InvalidFormat),
        ("openai.", ConfigApiCode::InvalidFormat),
    ] {
        let config = goal_config(
            true,
            verifier,
            ConfigGoalBudgetLimits {
                token_limit: Some(100),
                cost_limit_usd: Some(1.0),
            },
        );
        let error = host
            .submit(
                &GoalHostSettings::from_config(&config, 42, "test-boot").unwrap(),
                ingress.clone(),
                driver.clone(),
                GoalCommand::Start {
                    paused: false,
                    budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                    objective: "finish the task".into(),
                },
            )
            .await
            .unwrap_err();
        assert_admission_error(error, code, "goal.verifier.model_provider");
    }
    assert_eq!(driver.binds.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn controller_rechecks_invalid_config_without_replacing_terminal_predecessor() {
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let controller = GoalController::new(store.clone() as Arc<dyn GoalTaskRegistry>);
    let ingress = matrix_ingress();
    let driver = recording_driver(&ingress);
    let host = GoalExecutionHost::new();
    let valid = valid_goal_config(true);

    let start = host
        .submit(
            &host_settings(&valid),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "preserve the terminal predecessor".into(),
            },
        )
        .await
        .unwrap();
    let GoalResponse::Started(started) = controller
        .submit(&host_settings(&valid), &start)
        .await
        .unwrap()
    else {
        panic!("expected initial Goal to start");
    };
    let cancel = host
        .submit(
            &host_settings(&valid),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Cancel,
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&valid), &cancel)
            .await
            .unwrap(),
        GoalResponse::Cancelled(_)
    ));
    let predecessor = store
        .current_goal_for_session(&ingress.session_key().durable_id())
        .await
        .unwrap()
        .expect("cancelled predecessor remains current");
    assert_eq!(predecessor.id, started.task_id);
    assert_eq!(predecessor.status, TaskStatus::Cancelled);

    let attempted_start = host
        .submit(
            &host_settings(&valid),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "must not replace predecessor".into(),
            },
        )
        .await
        .unwrap();
    let invalid_config = goal_config(
        true,
        "openai.missing",
        ConfigGoalBudgetLimits {
            token_limit: Some(100),
            cost_limit_usd: Some(1.0),
        },
    );
    let invalid = GoalHostSettings::from_config(&invalid_config, 42, "test-boot").unwrap();
    assert_admission_error(
        controller
            .submit(&invalid, &attempted_start)
            .await
            .unwrap_err(),
        ConfigApiCode::DanglingReference,
        "goal.verifier.model_provider",
    );
    let unchanged = store
        .current_goal_for_session(&ingress.session_key().durable_id())
        .await
        .unwrap()
        .expect("failed controller admission must retain predecessor");
    assert_eq!(unchanged.id, predecessor.id);
    assert_eq!(unchanged.status, TaskStatus::Cancelled);
    assert_eq!(unchanged.execution_epoch, predecessor.execution_epoch);
}

#[tokio::test]
async fn acquisition_rechecks_current_config_and_restored_config_can_acquire() {
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let controller = GoalController::new(store as Arc<dyn GoalTaskRegistry>);
    let ingress = matrix_ingress();
    let driver = Arc::new(ExecutionDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        execution_acquires: AtomicUsize::new(0),
        delivered: Arc::new(AtomicUsize::new(0)),
    });
    let host = GoalExecutionHost::new();
    let valid = valid_goal_config(true);
    let start = host
        .submit(
            &host_settings(&valid),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "acquire only while the verifier remains configured".into(),
            },
        )
        .await
        .unwrap();
    let GoalResponse::Started(started) = controller
        .submit(&host_settings(&valid), &start)
        .await
        .unwrap()
    else {
        panic!("expected Goal to start under valid config");
    };
    let scope = GoalExecutionScope::new(
        started.task_id.as_str(),
        ingress.session_key().durable_id(),
        started.execution_epoch,
    )
    .unwrap();
    let invalid_config = goal_config(
        true,
        "openai.missing",
        ConfigGoalBudgetLimits {
            token_limit: Some(100),
            cost_limit_usd: Some(1.0),
        },
    );
    let invalid = GoalHostSettings::from_config(&invalid_config, 42, "test-boot").unwrap();
    assert_admission_error(
        match host
            .acquire_execution(&invalid, start, &scope, &GoalParentTurnCheckpoint::new())
            .await
        {
            Ok(_) => panic!("invalid current config must not acquire execution"),
            Err(error) => error,
        },
        ConfigApiCode::DanglingReference,
        "goal.verifier.model_provider",
    );
    assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);

    let restored = goal_config(
        true,
        "openai.default",
        ConfigGoalBudgetLimits {
            token_limit: Some(100),
            cost_limit_usd: Some(1.0),
        },
    );
    let fresh_submission = host
        .submit(
            &host_settings(&restored),
            ingress,
            driver.clone(),
            GoalCommand::Status,
        )
        .await
        .unwrap();
    drop(
        host.acquire_execution(
            &host_settings(&restored),
            fresh_submission,
            &scope,
            &GoalParentTurnCheckpoint::new(),
        )
        .await
        .unwrap(),
    );
    assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn invalid_verifier_preserves_admin_controls_and_rejected_resume_epoch() {
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let controller = GoalController::new(store.clone() as Arc<dyn GoalTaskRegistry>);
    let ingress = matrix_ingress();
    let driver = recording_driver(&ingress);
    let host = GoalExecutionHost::new();
    let valid = valid_goal_config(true);
    let start = host
        .submit(
            &host_settings(&valid),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "remain paused until valid config returns".into(),
            },
        )
        .await
        .unwrap();
    let GoalResponse::Started(_) = controller
        .submit(&host_settings(&valid), &start)
        .await
        .unwrap()
    else {
        panic!("expected Goal start");
    };
    let pause = host
        .submit(
            &host_settings(&valid),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Pause { immediate: false },
        )
        .await
        .unwrap();
    let GoalResponse::Paused(paused) = controller
        .submit(&host_settings(&valid), &pause)
        .await
        .unwrap()
    else {
        panic!("expected Goal pause");
    };

    let invalid_config = goal_config(
        true,
        "",
        ConfigGoalBudgetLimits {
            token_limit: Some(100),
            cost_limit_usd: Some(1.0),
        },
    );
    let resume = host
        .submit(
            &host_settings(&valid),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Resume { response: None },
        )
        .await
        .unwrap();
    assert_admission_error(
        controller
            .submit(
                &GoalHostSettings::from_config(&invalid_config, 42, "test-boot").unwrap(),
                &resume,
            )
            .await
            .unwrap_err(),
        ConfigApiCode::RequiredFieldEmpty,
        "goal.verifier.model_provider",
    );
    let after_rejection = store
        .current_goal_for_session(&ingress.session_key().durable_id())
        .await
        .unwrap()
        .expect("rejected resume leaves the paused task current");
    assert_eq!(after_rejection.status, TaskStatus::Paused);
    assert_eq!(after_rejection.execution_epoch, paused.execution_epoch);

    let invalid_limits = goal_config(
        true,
        "openai.default",
        ConfigGoalBudgetLimits {
            token_limit: Some(i64::MAX as u64 + 1),
            cost_limit_usd: Some(1.0),
        },
    );
    let status = host
        .submit(
            &GoalHostSettings::from_config(&invalid_limits, 42, "test-boot").unwrap(),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Status,
        )
        .await
        .unwrap();
    let GoalResponse::Status(status) = controller
        .submit(
            &GoalHostSettings::from_config(&invalid_limits, 42, "test-boot").unwrap(),
            &status,
        )
        .await
        .unwrap()
    else {
        panic!("invalid defaults must not block Status");
    };
    assert_eq!(status.status, TaskStatus::Paused);
    assert_eq!(status.execution_epoch, paused.execution_epoch);

    let commands = [
        (GoalCommand::Status, 0),
        (GoalCommand::Budget, 1),
        (
            GoalCommand::SetBudget(zeroclaw_commands::goal::GoalBudgetSelection::Limits(
                zeroclaw_commands::goal::GoalBudgetLimits {
                    token_limit: Some(12),
                    cost_limit_usd: None,
                },
            )),
            2,
        ),
        (GoalCommand::Pause { immediate: false }, 3),
        (GoalCommand::Cancel, 4),
        (GoalCommand::Help, 5),
    ];
    for (command, expected) in commands {
        let submission = host
            .submit(
                &GoalHostSettings::from_config(&invalid_config, 42, "test-boot").unwrap(),
                ingress.clone(),
                driver.clone(),
                command,
            )
            .await
            .unwrap();
        let response = controller
            .submit(
                &GoalHostSettings::from_config(&invalid_config, 42, "test-boot").unwrap(),
                &submission,
            )
            .await
            .unwrap();
        assert!(
            matches!(
                (&response, expected),
                (GoalResponse::Status(_), 0)
                    | (GoalResponse::Budget(_), 1)
                    | (GoalResponse::BudgetUpdated(_), 2)
                    | (GoalResponse::AlreadyPaused(_), 3)
                    | (GoalResponse::Cancelled(_), 4)
                    | (GoalResponse::Help, 5)
            ),
            "unexpected response for command {expected}: {response:?}"
        );
    }
    assert_eq!(driver.binds.load(Ordering::SeqCst), 9);
}

#[tokio::test]
async fn disabled_config_keeps_invalid_verifier_nonblocking() {
    let ingress = matrix_ingress();
    let driver = recording_driver(&ingress);
    let host = GoalExecutionHost::new();
    for verifier in ["openai.missing", ""] {
        let mut config = goal_config(
            false,
            verifier,
            ConfigGoalBudgetLimits {
                token_limit: Some(100),
                cost_limit_usd: Some(1.0),
            },
        );
        // Strict validation needs the agent's existing provider and a risk profile; Goal stays disabled.
        let main = config.agents.get_mut("main").unwrap();
        main.model_provider = "openai.default".into();
        main.risk_profile = "default".into();
        config.risk_profiles.insert(
            "default".into(),
            zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        let validation = config.validate();
        assert!(
            validation.is_ok(),
            "disabled configuration must validate: {:#}",
            validation.unwrap_err()
        );
        let submission = host
            .submit(
                &GoalHostSettings::from_config(&config, 42, "test-boot").unwrap(),
                ingress.clone(),
                driver.clone(),
                GoalCommand::Status,
            )
            .await
            .unwrap();
        let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
        let controller = GoalController::new(store as Arc<dyn GoalTaskRegistry>);
        assert!(matches!(
            controller
                .submit(
                    &GoalHostSettings::from_config(&config, 42, "test-boot").unwrap(),
                    &submission,
                )
                .await
                .unwrap(),
            GoalResponse::Disabled
        ));
        let scope =
            GoalExecutionScope::new("goal-1", ingress.session_key().durable_id(), 1).unwrap();
        let error = match host
            .acquire_execution(
                &GoalHostSettings::from_config(&config, 42, "test-boot").unwrap(),
                submission,
                &scope,
                &GoalParentTurnCheckpoint::new(),
            )
            .await
        {
            Ok(_) => panic!("disabled Goal Mode must not acquire execution"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("disabled"));
    }
    assert_eq!(driver.binds.load(Ordering::SeqCst), 0);
    assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn explicit_unlimited_goal_defaults_remain_unlimited() {
    let config = goal_config(
        true,
        "openai.default",
        ConfigGoalBudgetLimits {
            token_limit: Some(0),
            cost_limit_usd: Some(0.0),
        },
    );
    let ingress = matrix_ingress();
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let controller = GoalController::new(store as Arc<dyn GoalTaskRegistry>);
    let submission = GoalExecutionHost::new()
        .submit(
            &host_settings(&config),
            ingress,
            recording_driver(&matrix_ingress()),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "use explicitly unlimited defaults".into(),
            },
        )
        .await
        .unwrap();
    let GoalResponse::Started(started) = controller
        .submit(&host_settings(&config), &submission)
        .await
        .unwrap()
    else {
        panic!("expected Goal start with unlimited defaults");
    };
    assert_eq!(started.token_limit, None);
    assert_eq!(started.cost_limit_usd, None);
}

#[tokio::test]
async fn start_without_budget_flags_or_defaults_returns_budget_required() {
    for ingress in [matrix_ingress(), zerocode_ingress("main")] {
        let session_id = ingress.session_key().durable_id();
        let driver = recording_driver(&ingress);
        let mut config = valid_goal_config(true);
        config.goal.default_token_limit = None;
        config.goal.default_cost_limit_usd = None;
        let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
        let controller = GoalController::new(store.clone() as Arc<dyn GoalTaskRegistry>);
        let submission = GoalExecutionHost::new()
            .submit(
                &host_settings(&config),
                ingress,
                driver.clone(),
                GoalCommand::Start {
                    paused: false,
                    budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                    objective: "start without a configured budget".into(),
                },
            )
            .await
            .unwrap();

        assert!(matches!(
            controller
                .submit(&host_settings(&config), &submission)
                .await
                .unwrap(),
            GoalResponse::BudgetRequired
        ));
        assert!(
            store
                .current_goal_for_session(&session_id)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn goal_budget_value_has_one_type_across_public_paths() {
    let configured = ConfigGoalBudgetLimits {
        token_limit: Some(10),
        cost_limit_usd: Some(2.5),
    };
    let command: zeroclaw_commands::goal::GoalBudgetLimits = configured;
    let shared: zeroclaw_api::goal::GoalBudgetLimits = command;
    assert_eq!(shared, configured);
}

#[tokio::test]
async fn explicit_command_budgets_start_without_configured_defaults() {
    use zeroclaw_commands::goal::{GoalBudgetLimits, GoalBudgetSelection};

    for ingress in [matrix_ingress(), zerocode_ingress("main")] {
        for (budget, expected_tokens, expected_cost) in [
            (
                GoalBudgetSelection::Limits(GoalBudgetLimits {
                    token_limit: Some(10),
                    cost_limit_usd: None,
                }),
                Some(10),
                None,
            ),
            (
                GoalBudgetSelection::Limits(GoalBudgetLimits {
                    token_limit: None,
                    cost_limit_usd: Some(2.5),
                }),
                None,
                Some(2.5),
            ),
            (
                GoalBudgetSelection::Limits(GoalBudgetLimits {
                    token_limit: Some(10),
                    cost_limit_usd: Some(2.5),
                }),
                Some(10),
                Some(2.5),
            ),
            (GoalBudgetSelection::Unlimited, None, None),
        ] {
            let mut config = valid_goal_config(true);
            config.goal.default_token_limit = None;
            config.goal.default_cost_limit_usd = None;
            let driver = recording_driver(&ingress);
            let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
            let controller = GoalController::new(store as Arc<dyn GoalTaskRegistry>);
            let submission = GoalExecutionHost::new()
                .submit(
                    &host_settings(&config),
                    ingress.clone(),
                    driver,
                    GoalCommand::Start {
                        paused: false,
                        budget,
                        objective: "start with the explicit command budget".into(),
                    },
                )
                .await
                .unwrap();
            let GoalResponse::Started(started) = controller
                .submit(&host_settings(&config), &submission)
                .await
                .unwrap()
            else {
                panic!("expected explicit command budget to admit Goal start");
            };
            assert_eq!(started.token_limit, expected_tokens);
            assert_eq!(started.cost_limit_usd, expected_cost);
        }
    }
}

#[tokio::test]
async fn single_positive_default_starts_with_that_limit() {
    for ingress in [matrix_ingress(), zerocode_ingress("main")] {
        let mut config = goal_config(
            true,
            "openai.default",
            ConfigGoalBudgetLimits {
                token_limit: Some(500),
                cost_limit_usd: None,
            },
        );
        config.goal.default_cost_limit_usd = None;
        let driver = recording_driver(&ingress);
        let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
        let controller = GoalController::new(store as Arc<dyn GoalTaskRegistry>);
        let submission = GoalExecutionHost::new()
            .submit(
                &host_settings(&config),
                ingress,
                driver,
                GoalCommand::Start {
                    paused: false,
                    budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                    objective: "use the single configured token limit".into(),
                },
            )
            .await
            .unwrap();
        let GoalResponse::Started(started) = controller
            .submit(&host_settings(&config), &submission)
            .await
            .unwrap()
        else {
            panic!("expected positive token default to admit Goal start");
        };
        assert_eq!(started.token_limit, Some(500));
        assert_eq!(started.cost_limit_usd, None);
    }
}

#[tokio::test]
async fn zero_token_default_without_cost_default_returns_budget_required() {
    for ingress in [matrix_ingress(), zerocode_ingress("main")] {
        let session_id = ingress.session_key().durable_id();
        let mut config = goal_config(
            true,
            "openai.default",
            ConfigGoalBudgetLimits {
                token_limit: Some(0),
                cost_limit_usd: None,
            },
        );
        config.goal.default_cost_limit_usd = None;
        let driver = recording_driver(&ingress);
        let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
        let controller = GoalController::new(store.clone() as Arc<dyn GoalTaskRegistry>);
        let submission = GoalExecutionHost::new()
            .submit(
                &host_settings(&config),
                ingress,
                driver.clone(),
                GoalCommand::Start {
                    paused: false,
                    budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                    objective: "do not treat a zero-only default as a budget".into(),
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            controller
                .submit(&host_settings(&config), &submission)
                .await
                .unwrap(),
            GoalResponse::BudgetRequired
        ));
        assert!(
            store
                .current_goal_for_session(&session_id)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn invalid_defaults_reject_explicit_budget_start_with_typed_path() {
    use zeroclaw_commands::goal::{GoalBudgetLimits, GoalBudgetSelection};

    for ingress in [matrix_ingress(), zerocode_ingress("main")] {
        let config = goal_config(
            true,
            "openai.default",
            ConfigGoalBudgetLimits {
                token_limit: None,
                cost_limit_usd: Some(-1.0),
            },
        );
        let driver = recording_driver(&ingress);
        let error = GoalExecutionHost::new()
            .submit(
                &host_settings(&config),
                ingress,
                driver.clone(),
                GoalCommand::Start {
                    paused: false,
                    budget: GoalBudgetSelection::Limits(GoalBudgetLimits {
                        token_limit: Some(10),
                        cost_limit_usd: None,
                    }),
                    objective: "invalid defaults must reject before binding".into(),
                },
            )
            .await
            .unwrap_err();
        assert_admission_error(
            error,
            ConfigApiCode::InvalidNumericRange,
            "goal.default_cost_limit_usd",
        );
        assert_eq!(driver.binds.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn invalid_goal_limits_are_rejected_before_binding_with_typed_path() {
    let config = goal_config(
        true,
        "openai.default",
        ConfigGoalBudgetLimits {
            token_limit: Some(i64::MAX as u64 + 1),
            cost_limit_usd: Some(1.0),
        },
    );
    let ingress = matrix_ingress();
    let driver = recording_driver(&ingress);
    let error = GoalExecutionHost::new()
        .submit(
            &host_settings(&config),
            ingress,
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "must not start with an invalid limit".into(),
            },
        )
        .await
        .unwrap_err();
    assert_admission_error(
        error,
        ConfigApiCode::InvalidNumericRange,
        "goal.default_token_limit",
    );
    assert_eq!(driver.binds.load(Ordering::SeqCst), 0);
}

fn recording_driver(ingress: &GoalIngressContext) -> Arc<RecordingDriver> {
    Arc::new(RecordingDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        binds: AtomicUsize::new(0),
        execution_acquires: AtomicUsize::new(0),
    })
}

#[tokio::test]
async fn supplied_driver_must_match_the_trusted_ingress_before_binding() {
    let config = valid_goal_config(true);
    let ingress = matrix_ingress();
    let driver = Arc::new(RecordingDriver {
        binding: GoalSessionBinding::new(GoalSessionKey::zero_code("wrong-session").unwrap()),
        binds: AtomicUsize::new(0),
        execution_acquires: AtomicUsize::new(0),
    });

    let error = GoalExecutionHost::new()
        .submit(
            &host_settings(&config),
            ingress,
            driver.clone(),
            GoalCommand::Status,
        )
        .await
        .unwrap_err();

    assert!(error.to_string().contains("does not match"));
    assert_eq!(driver.binds.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn execution_scope_mismatch_is_rejected_before_driver_acquisition() {
    let config = valid_goal_config(true);
    let ingress = matrix_ingress();
    let driver = Arc::new(RecordingDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        binds: AtomicUsize::new(0),
        execution_acquires: AtomicUsize::new(0),
    });
    let scope = zeroclaw_goal::GoalExecutionScope::new("goal-1", "rpc_wrong-session", 1).unwrap();
    let host = GoalExecutionHost::new();
    let submission = host
        .submit(
            &host_settings(&config),
            ingress,
            driver.clone(),
            GoalCommand::Status,
        )
        .await
        .unwrap();

    let checkpoint = GoalParentTurnCheckpoint::new();
    let error = match host
        .acquire_execution(&host_settings(&config), submission, &scope, &checkpoint)
        .await
    {
        Ok(_) => panic!("mismatched scope must not acquire an execution lease"),
        Err(error) => error,
    };

    assert!(error.to_string().contains("does not match"));
    assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn mismatched_driver_key_is_rejected_before_binding() {
    let config = valid_goal_config(true);
    let ingress = matrix_ingress();
    let other_key = GoalSessionKey::matrix("matrix_other_room").unwrap();
    let driver = Arc::new(RecordingDriver {
        binding: GoalSessionBinding::new(other_key),
        binds: AtomicUsize::new(0),
        execution_acquires: AtomicUsize::new(0),
    });
    let error = GoalExecutionHost::new()
        .submit(
            &host_settings(&config),
            ingress,
            driver.clone(),
            GoalCommand::Status,
        )
        .await
        .unwrap_err();

    assert!(error.to_string().contains("trusted ingress"));
    assert_eq!(driver.binds.load(Ordering::SeqCst), 0);
    assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn driver_returning_a_different_binding_is_rejected_after_binding() {
    let config = valid_goal_config(true);
    let ingress = matrix_ingress();
    let returned_key = GoalSessionKey::matrix("matrix_other_room").unwrap();
    let driver = Arc::new(WrongBindingDriver {
        advertised: ingress.session_key().clone(),
        returned_binding: GoalSessionBinding::new(returned_key),
        binds: AtomicUsize::new(0),
    });

    let error = GoalExecutionHost::new()
        .submit(
            &host_settings(&config),
            ingress,
            driver.clone(),
            GoalCommand::Status,
        )
        .await
        .unwrap_err();

    assert!(error.to_string().contains("binding does not match"));
    assert_eq!(driver.binds.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn matching_execution_scope_returns_a_working_session_lease() {
    let config = valid_goal_config(true);
    let ingress = matrix_ingress();
    let delivered = Arc::new(AtomicUsize::new(0));
    let driver = Arc::new(ExecutionDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        execution_acquires: AtomicUsize::new(0),
        delivered: delivered.clone(),
    });
    let scope = GoalExecutionScope::new("goal-1", ingress.session_key().durable_id(), 1).unwrap();
    let operation = GoalOperationScope::new(scope.clone());
    let host = GoalExecutionHost::new();
    let submission = host
        .submit(
            &host_settings(&config),
            ingress,
            driver.clone(),
            GoalCommand::Status,
        )
        .await
        .unwrap();

    let checkpoint = GoalParentTurnCheckpoint::new();
    let mut lease = host
        .acquire_execution(&host_settings(&config), submission, &scope, &checkpoint)
        .await
        .unwrap();

    let parent_turn = GoalParentTurn {
        kind: GoalParentTurnKind::Start,
        objective: "finish the task".into(),
        working_history: Vec::new(),
    };
    let parent_input = goal_parent_turn_input(&parent_turn);
    assert!(
        lease
            .canonical_history(&parent_input)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        lease
            .run_parent_turn(&operation, parent_turn)
            .await
            .unwrap()
            .candidate(),
        "parent:finish the task"
    );
    assert_eq!(
        lease
            .run_verifier(
                &operation,
                GoalVerifierTurn {
                    objective: "finish the task".into(),
                    candidate: "candidate".into(),
                }
            )
            .await
            .unwrap(),
        GoalVerifierResult {
            response: "verifier:candidate".to_owned(),
            attribution: None,
        }
    );
    lease
        .append_parent_candidate("candidate".into())
        .await
        .unwrap();

    assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 1);
    assert_eq!(delivered.load(Ordering::SeqCst), 1);
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ScriptedStep {
    Parent(Vec<(String, String)>),
    AdmissionRefused(String),
    Append(String, TaskStatus, i64),
    Verifier(String),
    Resume(String),
    Checkpoint(TaskStatus),
}

#[derive(Clone, Copy)]
enum ScriptedFault {
    ConversationAttribution { verifier_input: u64, pause: bool },
    FailAppend,
    ParentSpendRefusalFixture,
    VerifierSpendRefusalFixture,
    VerifierOwnBudget,
    ParentUncleanSpendRefusal,
    ParentPairedSpendRefusal,
    ParentOwnBudgetAfterTools,
    ParentOwnBudgetCheckpointFails,
    ParentOwnBudgetUnknown,
    ParentOwnBudgetBeforeWork,
    ParentBudgetReleaseFailed,
    PauseDuringOwnBudgetCheckpoint,
    CancelDuringOwnBudgetCheckpoint,
    ReplaceDuringOwnBudgetCheckpoint,
    RealOwnBudgetToolTurn,
    RealOwnBudgetSummary,
    RealOwnBudgetTreeSummary,
    RealCompaction { trim: bool },
    RealOwnBudgetNestedTool,
    RealOwnBudgetBadHistory(ReplayFault),
    ParentCheckpointFails,
    ParentCheckpointFailsAfterNativeNotice,
    ParentUncleanSpendRefusalWithUnknownUsage,
    PauseDuringRefusalCheckpoint,
    ParentSpendRefusalWithUnknownUsage,
    PauseThenSpendRefusal,
    PauseDuringAppend,
    PauseDuringVerifier,
    ParentError,
    ParentPanic,
    PauseThenParentError,
    VerifierError,
    PauseThenVerifierError,
    PauseThenEmptyParent,
    ParentAccountingFailure,
    VerifierAccountingFailure,
    SettleIncomplete,
    ParentSpendRefusal(SpendRefusalCase),
    VerifierSpendRefusal(SpendRefusalCase),
    ParentOutcomeUnknown,
    ParentFallbackOutcomeUnknown,
    ParentAnthropic(AnthropicCase),
    PauseAfterParentOutcomeUnknown,
    PauseBeforeParentOutcomeUnknown,
    VerifierOutcomeUnknown,
    CorruptLedgerAfterParent,
    CorruptGoalAfterParent,
    PauseThenCorruptGoalAfterParent,
    CorruptGoalAfterVerifier,
    CorruptTaskAfterAppend,
    CorruptTaskAfterContinue,
    AbandonWithBlockedLedger,
    DropSettlement,
}

#[derive(Clone, Copy, Debug)]
enum SpendRefusalCase {
    Clean,
    Raw,
    SameText,
    NestedNegative,
    Superseded,
    TypedAccounting,
    Durable(GoalAccountingState),
    Pending,
    OperatorPause,
    Cancel,
    BadAccountingRead,
}

#[derive(Debug)]
struct ForeignSpendSource(anyhow::Error);

impl std::fmt::Display for ForeignSpendSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("fixture foreign spend source")
    }
}

impl std::error::Error for ForeignSpendSource {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

#[derive(Clone, Copy, Debug)]
enum AnthropicCase {
    Handoff,
    UnmatchedHandoff,
    HandoffRefusal,
    NoHandoff,
    OverflowingNativeInput,
    MissingTerminalModel,
    CompleteRefusal,
    CompleteHandoff,
    CompleteHandoffStreamed,
    UnattributedTerminal,
    CostLimitedUnpricedHandoff,
    KnownUnbilledFallback,
    KnownUnbilledFallbackStreamed,
    UnknownChargeFallback,
    MissingOutputFallback,
    UnattributedTerminalRefusal,
    AllRefused(&'static str),
}

#[derive(Clone, Copy)]
enum ReplayFault {
    Missing,
    Duplicate,
    Stray,
    Reordered,
    SaveFail,
    SaveUnknown,
}

struct ExecutionScript {
    parents: VecDeque<String>,
    verifiers: VecDeque<String>,
    steps: Vec<ScriptedStep>,
    events: Vec<zeroclaw_api::agent::TurnEvent>,
    fault: Option<ScriptedFault>,
    published_core_errors: Vec<String>,
    published_notices: Vec<zeroclaw_goal::GoalExecutionNotice>,
    provider_requests: Vec<Vec<ChatMessage>>,
    tool_executions: usize,
    tool_names: Vec<String>,
    nested_task_status: Option<TaskStatus>,
    tree_remaining: Vec<usize>,
}

struct GoalReplayProvider(Arc<StdMutex<ExecutionScript>>);

impl zeroclaw_api::attribution::Attributable for GoalReplayProvider {
    fn role(&self) -> zeroclaw_api::attribution::Role {
        use zeroclaw_api::attribution::{ModelProviderKind, ProviderKind, Role};
        Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
    }
    fn alias(&self) -> &str {
        "goal-replay-provider"
    }
}

#[async_trait]
impl zeroclaw_api::model_provider::ModelProvider for GoalReplayProvider {
    fn supports_native_tools(&self) -> bool {
        true
    }
    async fn chat_with_system(
        &self,
        _: Option<&str>,
        _: &str,
        _: &str,
        _: Option<f64>,
    ) -> anyhow::Result<String> {
        anyhow::bail!("fixture expects structured chat")
    }
    async fn chat(
        &self,
        request: zeroclaw_api::model_provider::ChatRequest<'_>,
        _: &str,
        _: Option<f64>,
    ) -> anyhow::Result<zeroclaw_api::model_provider::ChatResponse> {
        use zeroclaw_api::model_provider::{ChatResponse, TokenUsage, ToolCall};
        let mut script = self.0.lock().unwrap();
        script.provider_requests.push(request.messages.to_vec());
        let call_number = script.provider_requests.len();
        Ok(ChatResponse {
            text: match call_number {
                COMPACTION_OPERATION
                    if matches!(script.fault, Some(ScriptedFault::RealCompaction { .. })) =>
                {
                    assert!(request.tools.is_none());
                    assert!(
                        request
                            .messages
                            .iter()
                            .any(|m| m.content.contains("earlier question"))
                    );
                    Some("older turns summarized".into())
                }
                3.. => Some("done".into()),
                _ => None,
            },
            tool_calls: match call_number {
                1 => vec![ToolCall {
                    id: "private-call-1".into(),
                    name: "session_prompt_list".into(),
                    arguments: "{}".into(),
                    extra_content: None,
                }],
                2 => vec![ToolCall {
                    id: "fixture-call-1".into(),
                    name: "fixture_tool".into(),
                    arguments: "{}".into(),
                    extra_content: None,
                }],
                _ => Vec::new(),
            },
            usage: Some(TokenUsage {
                input_tokens: Some(
                    if call_number == 3
                        && matches!(
                            script.fault,
                            Some(ScriptedFault::RealCompaction { trim: true })
                        )
                    {
                        TRIM_INPUT
                    } else {
                        10
                    },
                ),
                output_tokens: Some(2),
                cached_input_tokens: Some(0),
                cache_creation_input_tokens: Some(0),
                ..Default::default()
            }),
            reasoning_content: None,
        })
    }
}

struct GoalReplayTool {
    script: Arc<StdMutex<ExecutionScript>>,
    name: &'static str,
    store: Arc<SqliteTaskStore>,
    scope: GoalExecutionScope,
}
zeroclaw_api::mock_tool_attribution!(GoalReplayTool);

#[async_trait]
impl zeroclaw_api::tool::Tool for GoalReplayTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "fixture tool"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    async fn execute(
        &self,
        _: serde_json::Value,
    ) -> anyhow::Result<zeroclaw_api::tool::ToolResult> {
        let nested = {
            let mut script = self.script.lock().unwrap();
            script.tool_executions += 1;
            script.tool_names.push(self.name.to_owned());
            self.name == "fixture_tool"
                && matches!(script.fault, Some(ScriptedFault::RealOwnBudgetNestedTool))
        };
        if nested {
            let accountant = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
                .try_with(Clone::clone)?
                .expect("fixture requires Goal accounting");
            let result = accountant
                .admit(GoalOperationRequest::new("fallback", "model"))
                .await;
            let task = self
                .store
                .current_goal_for_session(self.scope.session_id())
                .await?
                .unwrap();
            self.script.lock().unwrap().nested_task_status = Some(task.status);
            result?;
            accountant.release_unstarted().await?;
        }
        Ok(zeroclaw_api::tool::ToolResult {
            success: true,
            output: if self.name == "session_prompt_list" {
                "PRIVATE_FIXTURE"
            } else {
                "fixture result"
            }
            .into(),
            error: None,
        })
    }
}

struct ScriptedDriver {
    binding: GoalSessionBinding,
    store: Arc<SqliteTaskStore>,
    sessions: Arc<SqliteSessionBackend>,
    script: Arc<StdMutex<ExecutionScript>>,
    control_db: PathBuf,
    ledger_file: PathBuf,
}

struct ScriptedLease {
    session_key: GoalSessionKey,
    store: Arc<SqliteTaskStore>,
    sessions: Arc<SqliteSessionBackend>,
    script: Arc<StdMutex<ExecutionScript>>,
    scope: Option<GoalExecutionScope>,
    control_db: PathBuf,
    ledger_file: PathBuf,
    partial_messages: Vec<ChatMessage>,
}

async fn pause_scripted_goal(store: &SqliteTaskStore, scope: &GoalExecutionScope) {
    assert_eq!(
        store
            .pause_session_goal(
                scope.task_id(),
                scope.session_id(),
                scope.execution_epoch(),
                GoalPauseState {
                    reason: GoalPauseReason::OperatorPaused,
                    description: None,
                    blockers: Vec::new(),
                },
            )
            .await
            .unwrap(),
        GoalTransitionResult::Applied
    );
}

impl ScriptedLease {
    async fn spend_refusal(
        &self,
        scope: &GoalExecutionScope,
        case: SpendRefusalCase,
    ) -> anyhow::Error {
        use zeroclaw_api::turn_stop::{TurnStop, TurnStopCode, tag};
        use zeroclaw_goal::accounting::GoalOrdinarySpendRefusal;

        if matches!(
            case,
            SpendRefusalCase::Durable(_) | SpendRefusalCase::Pending
        ) {
            // Record uncertainty at the real registry owner after execution
            // begins, so the engine's initial admission is not the tested guard.
            assert_eq!(
                self.store
                    .admit_pending_operation(
                        scope.task_id(),
                        scope.session_id(),
                        scope.execution_epoch(),
                        "refused-prior-call",
                    )
                    .await
                    .unwrap(),
                GoalTransitionResult::Applied
            );
            if let SpendRefusalCase::Durable(state) = case {
                assert_eq!(
                    self.store
                        .settle_pending_operation(
                            scope.task_id(),
                            scope.session_id(),
                            scope.execution_epoch(),
                            "refused-prior-call",
                            state,
                        )
                        .await
                        .unwrap(),
                    GoalTransitionResult::Applied
                );
            }
        }
        match case {
            SpendRefusalCase::OperatorPause => self.pause(scope).await,
            SpendRefusalCase::Cancel => {
                assert_eq!(
                    self.store
                        .finish_session_goal(
                            scope.task_id(),
                            scope.session_id(),
                            scope.execution_epoch(),
                            TaskStatus::Cancelled,
                            Some("operator_cancel".into()),
                        )
                        .await
                        .unwrap(),
                    GoalTransitionResult::Applied
                );
            }
            SpendRefusalCase::BadAccountingRead => {
                let connection = rusqlite::Connection::open(&self.control_db).unwrap();
                connection
                    .execute(
                        "UPDATE goal_tasks SET blockers_json = 'invalid-json' WHERE task_id = ?1",
                        [scope.task_id()],
                    )
                    .unwrap();
            }
            _ => {}
        }
        let native = || {
            anyhow::Error::new(TurnStop::fatal(
                TurnStopCode::BudgetExhausted,
                "fixture ordinary daily spend refused",
            ))
        };
        if matches!(case, SpendRefusalCase::Raw) {
            return native();
        }
        if matches!(case, SpendRefusalCase::SameText) {
            return anyhow::Error::msg("fixture ordinary daily spend refused");
        }
        let inner = if matches!(case, SpendRefusalCase::NestedNegative) {
            anyhow::Error::new(GoalOrdinarySpendRefusal::new(native(), false))
        } else {
            native()
        };
        let checked = anyhow::Error::new(GoalOrdinarySpendRefusal::new(
            anyhow::Error::new(ForeignSpendSource(inner)),
            true,
        ));
        match case {
            SpendRefusalCase::Superseded => tag(
                checked,
                TurnStop::close_out(TurnStopCode::StepTimeout, "fixture decisive timeout"),
            ),
            SpendRefusalCase::TypedAccounting => GoalAccountingFailure::with_operation_source(
                GoalAccountingState::Invalid,
                false,
                checked,
            )
            .into(),
            _ => checked,
        }
    }

    async fn settle_conversation_fixture(
        &self,
        providers: &[&str],
        input: u64,
        pause: Option<&GoalExecutionScope>,
    ) -> anyhow::Result<()> {
        let accountant = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .try_with(Clone::clone)?
            .expect("fixture requires Goal accounting");
        accountant
            .admit(GoalOperationRequest::new("primary", "model"))
            .await?;
        if let Some(scope) = pause {
            self.pause(scope).await;
        }
        let events = providers
            .iter()
            .map(|provider| zeroclaw_goal::accounting::GoalUsageEvent {
                provider_ref: (*provider).to_owned(),
                model: "model".to_owned(),
                usage: zeroclaw_api::model_provider::TokenUsage {
                    input_tokens: Some(input),
                    output_tokens: Some(1),
                    cached_input_tokens: Some(0),
                    cache_creation_input_tokens: Some(0),
                    ..Default::default()
                },
                pricing: zeroclaw_goal::accounting::GoalUsagePricing::RateSheet,
            })
            .collect();
        accountant
            .settle(GoalOperationSettlement {
                accounting_state: GoalAccountingState::Complete,
                events,
                issues: Vec::new(),
            })
            .await
    }

    async fn run_real_budget_tool_loop(
        &mut self,
        mut history: Vec<ChatMessage>,
    ) -> anyhow::Result<GoalParentTurnResult> {
        use zeroclaw_runtime::agent::turn::{
            LoopKnobs, ResolvedAgentExecution, ResolvedModelAccess, ToolLoop, run_tool_call_loop,
        };
        use zeroclaw_runtime::tools::scoped::{ScopedAssembly, ScopedToolRegistry};

        if history.is_empty() {
            history.push(ChatMessage::user("perform the fixture work"));
        }
        let mut new_messages = Vec::new();
        let foreground = zeroclaw_runtime::goal_accounting::GoalForegroundContext::new_root(
            self.scope.clone().unwrap(),
            zeroclaw_runtime::control_plane::ControlPlaneHandle::open(
                self.control_db.parent().expect("fixture control directory"),
            )?,
            tokio_util::sync::CancellationToken::new(),
            Some(tokio::time::Instant::now() + Duration::from_secs(60)),
        );
        let provider = GoalReplayProvider(Arc::clone(&self.script));
        let config = Config::default();
        let security = Arc::new(zeroclaw_runtime::security::SecurityPolicy::default());
        let registry = ScopedToolRegistry::assemble(ScopedAssembly {
            config: &config,
            agent_alias: "main",
            interactive: false,
            security: &security,
            built: zeroclaw_runtime::tools::AllToolsResult::from_prebuilt_tools(vec![
                Box::new(GoalReplayTool {
                    script: Arc::clone(&self.script),
                    name: "session_prompt_list",
                    store: Arc::clone(&self.store),
                    scope: self.scope.clone().unwrap(),
                }),
                Box::new(GoalReplayTool {
                    script: Arc::clone(&self.script),
                    name: "fixture_tool",
                    store: Arc::clone(&self.store),
                    scope: self.scope.clone().unwrap(),
                }),
            ]),
            skills: &[],
            runtime: Arc::new(zeroclaw_runtime::platform::NativeRuntime::new()),
            caller_allowed: None,
            connect_mcp: false,
            connect_peripherals: false,
            exclude_memory: true,
            acp_delivery: false,
            list_deferred_mcp_specs: false,
            emit_assembly_logs: false,
            mcp_registry: None,
        })
        .await
        .registry;
        let observer = zeroclaw_runtime::observability::NoopObserver {};
        let multimodal = zeroclaw_config::schema::MultimodalConfig::default();
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        let compact = matches!(
            self.script.lock().unwrap().fault,
            Some(ScriptedFault::RealCompaction { .. })
        );
        let knobs = LoopKnobs {
            summary_compaction: compact.then_some(
                zeroclaw_runtime::agent::turn::SummaryCompaction {
                    threshold_ratio: 0.0001,
                    summary_max_chars: 400,
                    source_max_chars: 4000,
                    timeout_secs: 10,
                    tool_result_chars: 200,
                    max_history_turns: 50,
                },
            ),
            ..Default::default()
        };
        let max_tool_iterations = if matches!(
            self.script.lock().unwrap().fault,
            Some(ScriptedFault::RealOwnBudgetSummary)
        ) {
            2
        } else {
            3
        };
        let shared_budget = matches!(
            self.script.lock().unwrap().fault,
            Some(ScriptedFault::RealOwnBudgetTreeSummary)
        )
        .then(|| zeroclaw_runtime::agent::execution_tree_budget::ExecutionTreeBudget::root(3));
        let observed_tree_budget = shared_budget.clone();
        let trim = matches!(
            self.script.lock().unwrap().fault,
            Some(ScriptedFault::RealCompaction { trim: true })
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(128);
        let mut breadcrumb = false;
        let mut preamble = None;
        let run = zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED.scope(
            true,
            run_tool_call_loop(ToolLoop {
                exec: ResolvedAgentExecution {
                    live_sop_interactive: false,
                    model_access: ResolvedModelAccess {
                        model_provider: &provider,
                        provider_name: "fallback",
                        model: "model",
                        dispatch_model: "model",
                        temperature: None,
                    },
                    tools_registry: &registry,
                    observer: &observer,
                    silent: true,
                    approval: None,
                    multimodal_config: &multimodal,
                    config: None,
                    max_tool_iterations,
                    hooks: None,
                    excluded_tools: &[],
                    dedup_exempt_tools: &[],
                    activated_tools: None,
                    model_switch_callback: None,
                    pacing: &pacing,
                    strict_tool_parsing: false,
                    parallel_tools: false,
                    max_tool_result_chars: 0,
                    keep_tool_context_turns: 2,
                    context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(
                        100_000,
                    ),
                    context_limits_resolver: None,
                    receipt_generator: None,
                    knobs: &knobs,
                    security: None,
                },
                history: &mut history,
                history_has_trim_breadcrumb: &mut breadcrumb,
                injected_memory_preamble: &mut preamble,
                channel_name: "test",
                channel_reply_target: None,
                cancellation_token: None,
                on_delta: None,
                shared_budget,
                channel: None,
                collected_receipts: None,
                event_tx: trim.then_some(tx),
                steering: None,
                new_messages_out: Some(&mut new_messages),
                image_cache: None,
                memory: None,
                ingress: zeroclaw_api::ingress::IngressContext::sub_turn(),
                agent_alias: None,
                parent_agent_alias: None,
                turn_id: "goal-replay-test",
                served_route_sink: None,
                sop_reassembly: None,
                capability_binding: None,
            }),
        );
        let result = foreground.scope(run).await;
        if trim {
            use zeroclaw_api::agent::{TokenCountSource, TurnEvent};
            let mut trims = Vec::new();
            while let Ok(event) = rx.try_recv() {
                if let TurnEvent::HistoryTrimmed {
                    tokens_after_source,
                    dropped_messages,
                    ..
                } = event
                {
                    assert!(dropped_messages >= 2);
                    trims.push(tokens_after_source);
                }
            }
            assert_eq!(trims, [Some(TokenCountSource::Calibrated)]);
            assert!(breadcrumb);
            assert!(!history.iter().any(|row| row.content == "earlier answer"));
            assert_eq!(history.last().unwrap().content, "done");
        }
        if let Some(budget) = observed_tree_budget {
            self.script
                .lock()
                .unwrap()
                .tree_remaining
                .push(budget.remaining());
        }
        if let Some(ScriptedFault::RealOwnBudgetBadHistory(fault)) =
            self.script.lock().unwrap().fault
        {
            let positions: Vec<usize> = new_messages
                .iter()
                .enumerate()
                .filter_map(|(index, row)| (row.role == "tool").then_some(index))
                .collect();
            match fault {
                ReplayFault::Missing if !positions.is_empty() => {
                    new_messages.remove(*positions.last().unwrap());
                }
                ReplayFault::Duplicate if !positions.is_empty() => {
                    let index = positions[0];
                    new_messages.insert(index + 1, new_messages[index].clone());
                }
                ReplayFault::Stray if !positions.is_empty() => {
                    new_messages[positions[0]] =
                        ChatMessage::tool(r#"{"tool_call_id":"stray","content":"fixture result"}"#);
                }
                ReplayFault::Reordered if positions.len() >= 2 => {
                    new_messages.swap(positions[0], positions[1])
                }
                _ => {}
            }
        }
        match result {
            Ok(candidate) => GoalParentTurnResult::from_completed_agent_turn(candidate, history),
            Err(error) => {
                self.partial_messages = new_messages;
                Err(error)
            }
        }
    }

    fn ordinary_spend_refusal(clean_tool_phase: bool) -> anyhow::Error {
        use zeroclaw_api::turn_stop::{TurnStop, TurnStopCode};
        use zeroclaw_goal::accounting::GoalOrdinarySpendRefusal;

        let cause = anyhow::Error::new(TurnStop::fatal(
            TurnStopCode::BudgetExhausted,
            "fixture ordinary spend limit reached",
        ));
        anyhow::Error::new(GoalOrdinarySpendRefusal::new(cause, clean_tool_phase))
    }

    async fn run_anthropic(&self, case: AnthropicCase) -> anyhow::Result<String> {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method, matchers::path};
        use zeroclaw_api::attribution::{Attributable, ModelProviderKind, ProviderKind, Role};
        use zeroclaw_api::model_provider::{ChatRequest, ChatResponse, ModelProvider};
        use zeroclaw_providers::anthropic::AnthropicModelProvider;
        use zeroclaw_runtime::tools::scoped::{ScopedAssembly, ScopedToolRegistry};

        struct NonStreamingAnthropic(AnthropicModelProvider);

        impl Attributable for NonStreamingAnthropic {
            fn role(&self) -> Role {
                Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
            }

            fn alias(&self) -> &str {
                "test"
            }
        }

        #[async_trait]
        impl ModelProvider for NonStreamingAnthropic {
            async fn chat_with_system(
                &self,
                system: Option<&str>,
                message: &str,
                model: &str,
                temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                self.0
                    .chat_with_system(system, message, model, temperature)
                    .await
            }

            async fn chat(
                &self,
                request: ChatRequest<'_>,
                model: &str,
                temperature: Option<f64>,
            ) -> anyhow::Result<ChatResponse> {
                self.0.chat(request, model, temperature).await
            }
        }

        let server = MockServer::start().await;
        let streamed = matches!(
            case,
            AnthropicCase::CompleteHandoffStreamed | AnthropicCase::KnownUnbilledFallbackStreamed
        );
        let chargeability_case = matches!(
            case,
            AnthropicCase::KnownUnbilledFallback
                | AnthropicCase::KnownUnbilledFallbackStreamed
                | AnthropicCase::UnknownChargeFallback
                | AnthropicCase::MissingOutputFallback
                | AnthropicCase::AllRefused(_)
        );
        let content = if chargeability_case {
            let mut fallback = serde_json::json!({
                "type": "fallback", "from": {"model": "model-a"}, "to": {"model": "model-b"}
            });
            if !matches!(case, AnthropicCase::UnknownChargeFallback) {
                fallback["trigger"] = serde_json::json!({"type": "refusal", "category": "cyber"});
            }
            if matches!(case, AnthropicCase::AllRefused(_)) {
                serde_json::json!([fallback])
            } else {
                serde_json::json!([fallback, {"type": "text", "text": "done"}])
            }
        } else if matches!(case, AnthropicCase::UnattributedTerminalRefusal) {
            serde_json::json!([{"type": "fallback", "trigger": {"type": "refusal", "category": "cyber"}}])
        } else if matches!(
            case,
            AnthropicCase::NoHandoff | AnthropicCase::OverflowingNativeInput
        ) {
            serde_json::json!([{"type": "text", "text": "done"}])
        } else {
            serde_json::json!([{"type": "fallback"}, {"type": "text", "text": "done"}])
        };
        let refusal = matches!(
            case,
            AnthropicCase::HandoffRefusal
                | AnthropicCase::CompleteRefusal
                | AnthropicCase::UnattributedTerminalRefusal
                | AnthropicCase::AllRefused(_)
        );
        let terminal_input =
            if chargeability_case || matches!(case, AnthropicCase::UnattributedTerminalRefusal) {
                412
            } else if streamed {
                12
            } else {
                50
            };
        let terminal_output = if matches!(case, AnthropicCase::AllRefused(_)) {
            0
        } else if chargeability_case {
            264
        } else if matches!(case, AnthropicCase::UnattributedTerminalRefusal) {
            0
        } else {
            5
        };
        let mut usage =
            serde_json::json!({"input_tokens": terminal_input, "output_tokens": terminal_output});
        if matches!(case, AnthropicCase::OverflowingNativeInput) {
            // The top-level input only agrees with the exact iteration if
            // the extra cache token is silently lost to saturation.
            usage = serde_json::json!({
                "input_tokens": u64::MAX, "cache_read_input_tokens": 1, "output_tokens": 0,
                "iterations": [{
                    "type": "message", "input_tokens": u64::MAX - 1,
                    "cache_read_input_tokens": 1, "output_tokens": 0
                }]
            });
        } else if matches!(case, AnthropicCase::UnmatchedHandoff) {
            usage["iterations"] = serde_json::json!([{
                "type": "fallback_message",
                "model": "model-b",
                "input_tokens": terminal_input,
                "output_tokens": terminal_output,
            }]);
        } else if matches!(
            case,
            AnthropicCase::MissingTerminalModel
                | AnthropicCase::CompleteRefusal
                | AnthropicCase::CompleteHandoff
                | AnthropicCase::CompleteHandoffStreamed
                | AnthropicCase::UnattributedTerminal
                | AnthropicCase::UnattributedTerminalRefusal
                | AnthropicCase::CostLimitedUnpricedHandoff
                | AnthropicCase::KnownUnbilledFallback
                | AnthropicCase::KnownUnbilledFallbackStreamed
                | AnthropicCase::UnknownChargeFallback
                | AnthropicCase::MissingOutputFallback
                | AnthropicCase::AllRefused(_)
        ) {
            let terminal = if matches!(
                case,
                AnthropicCase::CompleteRefusal
                    | AnthropicCase::CompleteHandoff
                    | AnthropicCase::CompleteHandoffStreamed
                    | AnthropicCase::CostLimitedUnpricedHandoff
                    | AnthropicCase::KnownUnbilledFallback
                    | AnthropicCase::KnownUnbilledFallbackStreamed
                    | AnthropicCase::UnknownChargeFallback
                    | AnthropicCase::MissingOutputFallback
                    | AnthropicCase::AllRefused(_)
            ) {
                serde_json::json!({"type": "fallback_message", "model": "model-b", "input_tokens": terminal_input, "output_tokens": terminal_output})
            } else {
                serde_json::json!({"type": "fallback_message"})
            };
            let first = if chargeability_case {
                let mut first =
                    serde_json::json!({"type": "message", "model": "model-a", "input_tokens": 535});
                if !matches!(case, AnthropicCase::MissingOutputFallback) {
                    first["output_tokens"] = serde_json::json!(0);
                }
                first
            } else if streamed {
                serde_json::json!({"type": "message", "model": "model-a", "input_tokens": 10,
                    "cache_read_input_tokens": 4, "cache_creation_input_tokens": 1, "output_tokens": 2})
            } else {
                serde_json::json!({"type": "message", "model": "model-a", "input_tokens": 100, "output_tokens": 10})
            };
            usage["iterations"] = serde_json::json!([first, terminal]);
        }
        let mut response_body = serde_json::json!({
            "model": "model-b",
            "content": content,
            "stop_reason": if refusal { "refusal" } else { "end_turn" },
            "usage": usage
        });
        if let AnthropicCase::AllRefused(category) = case {
            response_body["stop_details"] = serde_json::json!({"category": category});
        }
        if matches!(
            case,
            AnthropicCase::UnattributedTerminal | AnthropicCase::UnattributedTerminalRefusal
        ) {
            response_body.as_object_mut().unwrap().remove("model");
        }
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(response_body))
            .expect(1)
            .mount(&server)
            .await;
        let provider = AnthropicModelProvider::builder("test")
            .credential(Some("test-key"))
            .base_url(&server.uri())
            .server_fallback_models(vec!["model-b".to_owned()])
            .build();
        let provider: Box<dyn ModelProvider> = if streamed {
            Box::new(NonStreamingAnthropic(provider))
        } else {
            Box::new(provider)
        };
        let config = Config::default();
        let security = Arc::new(zeroclaw_runtime::security::SecurityPolicy::default());
        let tools = ScopedToolRegistry::assemble(ScopedAssembly {
            config: &config,
            agent_alias: "main",
            interactive: false,
            security: &security,
            built: zeroclaw_runtime::tools::AllToolsResult::from_prebuilt_tools(Vec::new()),
            skills: &[],
            runtime: Arc::new(zeroclaw_runtime::platform::NativeRuntime::new()),
            caller_allowed: None,
            connect_mcp: false,
            connect_peripherals: false,
            exclude_memory: true,
            acp_delivery: false,
            list_deferred_mcp_specs: false,
            emit_assembly_logs: false,
            mcp_registry: None,
        })
        .await
        .registry;
        let directory = tempfile::tempdir()?;
        let mut agent = zeroclaw_runtime::agent::Agent::builder()
            .model_provider(provider)
            .tools(tools)
            .exclude_memory(true)
            .observer(Arc::new(zeroclaw_runtime::observability::NoopObserver {}))
            .tool_dispatcher(Box::new(
                zeroclaw_runtime::agent::dispatcher::NativeToolDispatcher,
            ))
            .workspace_dir(directory.path().to_path_buf())
            .model_name("model-a".to_owned())
            .model_provider_name("primary".to_owned())
            .build()?;
        if streamed {
            let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(64);
            let result = agent
                .turn_streamed("work on the goal", event_tx, None)
                .await
                .map(|(response, _)| response);
            self.script.lock().unwrap().events =
                std::iter::from_fn(|| event_rx.try_recv().ok()).collect();
            result
        } else {
            agent.turn("work on the goal").await
        }
    }

    async fn pause(&self, scope: &GoalExecutionScope) {
        pause_scripted_goal(&self.store, scope).await;
    }

    fn accounting_error() -> anyhow::Error {
        anyhow::Error::new(GoalAccountingFailure::settled(
            GoalAccountingState::Invalid,
            &["fixture pricing failed".to_owned()],
        ))
        .context("fixture turn context")
    }

    async fn settle_unknown(&self, scope: &GoalExecutionScope) -> anyhow::Result<()> {
        assert_eq!(
            self.store
                .admit_pending_operation(
                    scope.task_id(),
                    scope.session_id(),
                    scope.execution_epoch(),
                    "unknown-operation",
                )
                .await?,
            GoalTransitionResult::Applied
        );
        assert_eq!(
            self.store
                .settle_pending_operation(
                    scope.task_id(),
                    scope.session_id(),
                    scope.execution_epoch(),
                    "unknown-operation",
                    GoalAccountingState::OutcomeUnknown,
                )
                .await?,
            GoalTransitionResult::Applied
        );
        Ok(())
    }

    fn corrupt_goal_record(&self, scope: &GoalExecutionScope) -> anyhow::Result<()> {
        let conn = rusqlite::Connection::open(&self.control_db)?;
        assert_eq!(
            conn.execute(
                "UPDATE goal_tasks SET blockers_json = 'not-json' WHERE task_id = ?1",
                rusqlite::params![scope.task_id()],
            )?,
            1
        );
        Ok(())
    }
}

fn raw_task_state(db: &std::path::Path, id: &str) -> (String, Option<String>, i64) {
    rusqlite::Connection::open(db)
        .unwrap()
        .query_row(
            "SELECT status, error, execution_epoch FROM tasks WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
}

fn corrupt_task_record(db: &std::path::Path, task_id: &str) -> anyhow::Result<()> {
    let conn = rusqlite::Connection::open(db)?;
    assert_eq!(
        conn.execute(
            "UPDATE tasks SET depth = 'corrupt' WHERE id = ?1",
            rusqlite::params![task_id],
        )?,
        1
    );
    Ok(())
}

#[async_trait]
impl GoalSessionDriver for ScriptedDriver {
    fn session_key(&self) -> &GoalSessionKey {
        self.binding.session_key()
    }

    async fn bind(&self, _ingress: &GoalIngressContext) -> anyhow::Result<GoalSessionLease> {
        Ok(GoalSessionLease::new(self.binding.clone(), ()))
    }

    async fn acquire_execution(
        &self,
        _ingress: &GoalIngressContext,
        _scope: &GoalExecutionScope,
        _checkpoint: &GoalParentTurnCheckpoint,
    ) -> anyhow::Result<Box<dyn GoalSessionExecutionLease>> {
        Ok(Box::new(ScriptedLease {
            session_key: self.binding.session_key().clone(),
            store: Arc::clone(&self.store),
            sessions: Arc::clone(&self.sessions),
            script: Arc::clone(&self.script),
            scope: None,
            control_db: self.control_db.clone(),
            ledger_file: self.ledger_file.clone(),
            partial_messages: Vec::new(),
        }))
    }
}

#[async_trait]
impl GoalSessionExecutionLease for ScriptedLease {
    fn session_key(&self) -> &GoalSessionKey {
        &self.session_key
    }

    async fn canonical_history(
        &mut self,
        _input: &zeroclaw_goal::control::GoalParentTurnInput,
    ) -> anyhow::Result<Vec<ChatMessage>> {
        Ok(self.sessions.try_load(&self.session_key.durable_id())?)
    }

    async fn append_resume_response(&mut self, response: String) -> anyhow::Result<()> {
        self.sessions.append(
            &self.session_key.durable_id(),
            &ChatMessage::user(&response),
        )?;
        self.script
            .lock()
            .unwrap()
            .steps
            .push(ScriptedStep::Resume(response));
        Ok(())
    }

    async fn run_parent_turn(
        &mut self,
        operation: &GoalOperationScope,
        turn: GoalParentTurn,
    ) -> anyhow::Result<GoalParentTurnResult> {
        let scope = operation.execution();
        let real_history = turn.working_history.clone();
        if self.scope.is_none() {
            self.scope = Some(scope.clone());
        }
        let fault = {
            let mut script = self.script.lock().unwrap();
            script.steps.push(ScriptedStep::Parent(
                turn.working_history
                    .iter()
                    .map(|message| (message.role.clone(), message.content.clone()))
                    .collect(),
            ));
            script.fault
        };
        match fault {
            Some(ScriptedFault::ParentSpendRefusal(case)) => {
                return Err(self.spend_refusal(scope, case).await);
            }
            Some(ScriptedFault::ConversationAttribution { .. }) => {
                self.settle_conversation_fixture(&["primary", "fallback"], 1, None)
                    .await?;
            }
            Some(
                ScriptedFault::RealCompaction { .. }
                | ScriptedFault::RealOwnBudgetToolTurn
                | ScriptedFault::RealOwnBudgetSummary
                | ScriptedFault::RealOwnBudgetTreeSummary
                | ScriptedFault::RealOwnBudgetNestedTool
                | ScriptedFault::RealOwnBudgetBadHistory(_),
            ) => return self.run_real_budget_tool_loop(real_history).await,
            Some(ScriptedFault::ParentSpendRefusalFixture) => {
                return Err(Self::ordinary_spend_refusal(true));
            }
            Some(ScriptedFault::ParentBudgetReleaseFailed) => {
                let refusal = zeroclaw_goal::accounting::GoalOrdinarySpendRefusal::new(
                    zeroclaw_goal::accounting::GoalBudgetExhausted::default().into(),
                    true,
                );
                return Err(
                    zeroclaw_runtime::agent::cost::test_with_goal_budget_release_failure(
                        refusal.into(),
                        anyhow::Error::msg("fixture release outcome uncertain"),
                    ),
                );
            }
            Some(ScriptedFault::ParentOwnBudgetBeforeWork) => {
                let accountant = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
                    .try_with(Clone::clone)?
                    .expect("fixture requires Goal accounting");
                if let Err(error) = accountant
                    .admit(GoalOperationRequest::new("fallback", "model"))
                    .await
                {
                    return Err(zeroclaw_goal::accounting::GoalOrdinarySpendRefusal::new(
                        error, true,
                    )
                    .into());
                }
                accountant.release_unstarted().await?;
            }
            Some(
                ScriptedFault::ParentOwnBudgetAfterTools
                | ScriptedFault::ParentOwnBudgetCheckpointFails
                | ScriptedFault::ParentOwnBudgetUnknown
                | ScriptedFault::PauseDuringOwnBudgetCheckpoint
                | ScriptedFault::CancelDuringOwnBudgetCheckpoint
                | ScriptedFault::ReplaceDuringOwnBudgetCheckpoint,
            ) => {
                let accountant = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
                    .try_with(Clone::clone)?
                    .expect("fixture requires Goal accounting");
                accountant
                    .admit(GoalOperationRequest::new("fallback", "model"))
                    .await?;
                accountant
                    .settle(GoalOperationSettlement {
                        accounting_state: GoalAccountingState::Complete,
                        issues: Vec::new(),
                        events: vec![zeroclaw_goal::accounting::GoalUsageEvent {
                            provider_ref: "fallback".into(),
                            model: "model".into(),
                            usage: zeroclaw_api::model_provider::TokenUsage {
                                input_tokens: Some(10),
                                output_tokens: Some(2),
                                cached_input_tokens: Some(0),
                                cache_creation_input_tokens: Some(0),
                                ..Default::default()
                            },
                            pricing: zeroclaw_goal::accounting::GoalUsagePricing::RateSheet,
                        }],
                    })
                    .await?;
                assert_eq!(
                    self.store
                        .update_session_goal_limits(
                            scope.task_id(),
                            scope.session_id(),
                            scope.execution_epoch(),
                            Some(1),
                            None,
                        )
                        .await?,
                    GoalTransitionResult::Applied
                );
                if matches!(fault, Some(ScriptedFault::ParentOwnBudgetUnknown)) {
                    self.settle_unknown(scope).await?;
                }
                let error = accountant
                    .admit(GoalOperationRequest::new("fallback", "model"))
                    .await
                    .expect_err("fixture must reach its Goal limit");
                return Err(
                    zeroclaw_goal::accounting::GoalOrdinarySpendRefusal::new(error, false).into(),
                );
            }
            Some(
                ScriptedFault::ParentUncleanSpendRefusal
                | ScriptedFault::ParentPairedSpendRefusal
                | ScriptedFault::ParentCheckpointFails
                | ScriptedFault::PauseDuringRefusalCheckpoint,
            ) => {
                return Err(Self::ordinary_spend_refusal(false));
            }
            Some(ScriptedFault::ParentCheckpointFailsAfterNativeNotice) => {
                let error = Self::ordinary_spend_refusal(false);
                self.publish_goal_core_error(&error).await?;
                return Err(error);
            }
            Some(ScriptedFault::ParentUncleanSpendRefusalWithUnknownUsage) => {
                self.settle_unknown(scope).await?;
                return Err(Self::ordinary_spend_refusal(false));
            }
            Some(ScriptedFault::ParentSpendRefusalWithUnknownUsage) => {
                self.settle_unknown(scope).await?;
                return Err(Self::ordinary_spend_refusal(true));
            }
            Some(ScriptedFault::PauseThenSpendRefusal) => {
                self.pause(scope).await;
                return Err(Self::ordinary_spend_refusal(true));
            }
            Some(ScriptedFault::ParentError) => anyhow::bail!("fixture provider failed"),
            Some(ScriptedFault::ParentPanic) => panic!("fixture parent panicked"),
            Some(ScriptedFault::PauseThenParentError) => {
                self.pause(scope).await;
                anyhow::bail!("fixture provider failed");
            }
            Some(ScriptedFault::PauseThenEmptyParent) => self.pause(scope).await,
            Some(ScriptedFault::ParentAccountingFailure) => {
                return Err(Self::accounting_error());
            }
            Some(
                ScriptedFault::ParentOutcomeUnknown | ScriptedFault::PauseAfterParentOutcomeUnknown,
            ) => {
                self.settle_unknown(scope).await?;
                if matches!(fault, Some(ScriptedFault::PauseAfterParentOutcomeUnknown)) {
                    self.pause(scope).await;
                }
                anyhow::bail!("fixture parent interrupted");
            }
            Some(ScriptedFault::PauseBeforeParentOutcomeUnknown) => {
                assert_eq!(
                    self.store
                        .admit_pending_operation(
                            scope.task_id(),
                            scope.session_id(),
                            scope.execution_epoch(),
                            "unknown-operation",
                        )
                        .await?,
                    GoalTransitionResult::Applied
                );
                self.pause(scope).await;
                assert_eq!(
                    self.store
                        .settle_pending_operation(
                            scope.task_id(),
                            scope.session_id(),
                            scope.execution_epoch(),
                            "unknown-operation",
                            GoalAccountingState::OutcomeUnknown,
                        )
                        .await?,
                    GoalTransitionResult::Applied
                );
                anyhow::bail!("fixture parent interrupted");
            }
            Some(ScriptedFault::SettleIncomplete) => {
                assert_eq!(
                    self.store
                        .admit_pending_operation(
                            scope.task_id(),
                            scope.session_id(),
                            scope.execution_epoch(),
                            "fixture-operation",
                        )
                        .await?,
                    GoalTransitionResult::Applied
                );
                assert_eq!(
                    self.store
                        .settle_pending_operation(
                            scope.task_id(),
                            scope.session_id(),
                            scope.execution_epoch(),
                            "fixture-operation",
                            GoalAccountingState::Invalid,
                        )
                        .await?,
                    GoalTransitionResult::Applied
                );
            }
            Some(ScriptedFault::ParentFallbackOutcomeUnknown) => {
                let accounting = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
                    .try_with(Clone::clone)?
                    .expect("fixture requires Goal accounting");
                accounting
                    .admit(GoalOperationRequest::new("primary", "model"))
                    .await?;
                let _guard = accounting.admission_guard()?;
                accounting.mark_dispatch_entered();
                let event =
                    |provider: &str, input, output| zeroclaw_goal::accounting::GoalUsageEvent {
                        provider_ref: provider.into(),
                        model: "model".into(),
                        usage: zeroclaw_api::model_provider::TokenUsage {
                            input_tokens: Some(input),
                            output_tokens: Some(output),
                            cached_input_tokens: Some(0),
                            cache_creation_input_tokens: Some(0),
                            ..Default::default()
                        },
                        pricing: zeroclaw_goal::accounting::GoalUsagePricing::RateSheet,
                    };
                accounting
                    .settle(GoalOperationSettlement {
                        accounting_state: GoalAccountingState::OutcomeUnknown,
                        events: vec![event("primary", 10, 2), event("fallback", 15, 3)],
                        issues: Vec::new(),
                    })
                    .await?;
            }
            Some(ScriptedFault::ParentAnthropic(case)) => {
                let candidate = self.run_anthropic(case).await?;
                if matches!(case, AnthropicCase::CostLimitedUnpricedHandoff) {
                    let accounting = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
                        .try_with(Clone::clone)?
                        .expect("fixture requires Goal accounting");
                    let error = accounting
                        .admit(GoalOperationRequest::new("primary", "model-a"))
                        .await
                        .expect_err("unpriced Goal usage must refuse the next admission");
                    self.script
                        .lock()
                        .unwrap()
                        .steps
                        .push(ScriptedStep::AdmissionRefused(format!("{error:#}")));
                }
                let mut completed_history = turn.working_history;
                completed_history.push(ChatMessage::assistant(candidate.clone()));
                return GoalParentTurnResult::from_completed_agent_turn(
                    candidate,
                    completed_history,
                );
            }
            Some(ScriptedFault::CorruptLedgerAfterParent) => {
                use std::io::Write as _;

                let accounting = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
                    .try_with(Clone::clone)?
                    .expect("fixture requires Goal accounting");
                accounting
                    .admit(GoalOperationRequest::new("primary", "model"))
                    .await?;
                let guard = accounting.admission_guard()?;
                accounting.mark_dispatch_entered();
                accounting
                    .settle(GoalOperationSettlement {
                        accounting_state: GoalAccountingState::Complete,
                        issues: Vec::new(),
                        events: vec![zeroclaw_goal::accounting::GoalUsageEvent {
                            provider_ref: "primary".into(),
                            model: "model".into(),
                            usage: zeroclaw_api::model_provider::TokenUsage {
                                input_tokens: Some(10),
                                output_tokens: Some(2),
                                cached_input_tokens: Some(0),
                                cache_creation_input_tokens: Some(0),
                                ..Default::default()
                            },
                            pricing: zeroclaw_goal::accounting::GoalUsagePricing::RateSheet,
                        }],
                    })
                    .await?;
                drop(guard);
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&self.ledger_file)?
                    .write_all(b"{\"partial\":")?;
            }
            Some(ScriptedFault::CorruptGoalAfterParent) => self.corrupt_goal_record(scope)?,
            Some(ScriptedFault::PauseThenCorruptGoalAfterParent) => {
                self.pause(scope).await;
                let connection = rusqlite::Connection::open(&self.control_db)?;
                connection.execute(
                    "UPDATE goal_tasks SET blockers_json = 'not-json', pending_tool_batch_id = 'fixture-batch', pending_tool_epoch = ?2 WHERE task_id = ?1",
                    rusqlite::params![scope.task_id(), scope.execution_epoch()],
                )?;
            }
            Some(ScriptedFault::AbandonWithBlockedLedger | ScriptedFault::DropSettlement) => {
                let accounting = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
                    .try_with(Clone::clone)?
                    .expect("fixture requires Goal accounting");
                accounting
                    .admit(GoalOperationRequest::new("fallback", "model"))
                    .await?;
                let guard = accounting.admission_guard()?;
                accounting.mark_dispatch_entered();
                let settlement = GoalOperationSettlement {
                    accounting_state: GoalAccountingState::Complete,
                    issues: Vec::new(),
                    events: vec![zeroclaw_goal::accounting::GoalUsageEvent {
                        provider_ref: "fallback".into(),
                        model: "model".into(),
                        usage: zeroclaw_api::model_provider::TokenUsage {
                            input_tokens: Some(10),
                            output_tokens: Some(2),
                            cached_input_tokens: Some(0),
                            cache_creation_input_tokens: Some(0),
                            ..Default::default()
                        },
                        pricing: zeroclaw_goal::accounting::GoalUsagePricing::RateSheet,
                    }],
                };
                if matches!(fault, Some(ScriptedFault::AbandonWithBlockedLedger)) {
                    std::fs::create_dir_all(&self.ledger_file)?;
                    accounting.set_abandonment_settlement(Box::new(move || settlement));
                } else {
                    let mut pending = Box::pin(accounting.settle(settlement));
                    std::future::poll_fn(|cx| {
                        assert!(std::future::Future::poll(pending.as_mut(), cx).is_pending());
                        std::task::Poll::Ready(())
                    })
                    .await;
                    drop(pending);
                }
                drop(guard);
            }
            _ => {}
        }
        let candidate = self.script.lock().unwrap().parents.pop_front().unwrap();
        let mut completed_history = turn.working_history;
        completed_history.push(ChatMessage::assistant(candidate.clone()));
        GoalParentTurnResult::from_completed_agent_turn(candidate, completed_history)
    }

    async fn checkpoint_refused_parent_turn(
        &mut self,
        scope: &GoalExecutionScope,
    ) -> anyhow::Result<()> {
        let fault = self.script.lock().unwrap().fault;
        if matches!(
            fault,
            Some(
                ScriptedFault::RealOwnBudgetToolTurn
                    | ScriptedFault::RealOwnBudgetSummary
                    | ScriptedFault::RealOwnBudgetTreeSummary
                    | ScriptedFault::RealOwnBudgetNestedTool
                    | ScriptedFault::RealOwnBudgetBadHistory(_)
            )
        ) {
            self.partial_messages.retain(|row| {
                row.role != "system"
                    && !(row.role == "user"
                        && zeroclaw_runtime::agent::history_trim::is_max_iteration_summary_prompt(
                            &row.content,
                        ))
            });
            let raw = &self.partial_messages;
            let mut index = 0;
            let mut seen_calls = std::collections::HashSet::new();
            while index < raw.len() {
                let row = &raw[index];
                anyhow::ensure!(row.role != "tool", "stray fixture tool result");
                let parsed = serde_json::from_str::<serde_json::Value>(&row.content).ok();
                let calls = parsed
                    .as_ref()
                    .and_then(|value| value.get("tool_calls"))
                    .and_then(|value| value.as_array());
                if let Some(calls) = calls {
                    for call in calls {
                        let id = call
                            .get("id")
                            .and_then(serde_json::Value::as_str)
                            .ok_or_else(|| anyhow::Error::msg("missing fixture tool call ID"))?;
                        anyhow::ensure!(
                            seen_calls.insert(id.to_owned()),
                            "duplicate fixture tool call ID"
                        );
                        index += 1;
                        let result = raw
                            .get(index)
                            .ok_or_else(|| anyhow::Error::msg("missing fixture tool result"))?;
                        let result_value: serde_json::Value =
                            serde_json::from_str(&result.content)?;
                        anyhow::ensure!(
                            result.role == "tool"
                                && result_value.get("tool_call_id") == call.get("id"),
                            "unpaired fixture tool result"
                        );
                    }
                }
                index += 1;
            }
            anyhow::ensure!(
                !seen_calls.is_empty(),
                "fixture checkpoint has no tool pairs"
            );
            let history =
                zeroclaw_runtime::agent::prompt::redact_session_prompt_tool_exchanges_for_export(
                    raw,
                );
            anyhow::ensure!(
                history
                    .iter()
                    .all(|message| !message.content.contains("PRIVATE_FIXTURE")),
                "private fixture data survived export"
            );
            let task = self
                .store
                .current_goal_for_session(scope.session_id())
                .await?
                .unwrap();
            if matches!(
                fault,
                Some(ScriptedFault::RealOwnBudgetBadHistory(
                    ReplayFault::SaveFail
                ))
            ) {
                anyhow::bail!("fixture checkpoint write failed");
            }
            self.sessions
                .append_exchange(scope.session_id(), &history)?;
            if matches!(
                fault,
                Some(ScriptedFault::RealOwnBudgetBadHistory(
                    ReplayFault::SaveUnknown
                ))
            ) {
                anyhow::bail!("fixture checkpoint outcome unknown");
            }
            self.script
                .lock()
                .unwrap()
                .steps
                .push(ScriptedStep::Checkpoint(task.status));
            return Ok(());
        }
        if matches!(
            fault,
            Some(
                ScriptedFault::CancelDuringOwnBudgetCheckpoint
                    | ScriptedFault::ReplaceDuringOwnBudgetCheckpoint
            )
        ) {
            assert_eq!(
                self.store
                    .finish_session_goal(
                        scope.task_id(),
                        scope.session_id(),
                        scope.execution_epoch(),
                        TaskStatus::Cancelled,
                        None,
                    )
                    .await?,
                GoalTransitionResult::Applied
            );
            if matches!(fault, Some(ScriptedFault::ReplaceDuringOwnBudgetCheckpoint)) {
                let mut task = self
                    .store
                    .current_goal_for_session(scope.session_id())
                    .await?
                    .unwrap();
                task.id = "fixture-replacement-goal".to_owned();
                task.status = TaskStatus::Running;
                task.execution_epoch = 1;
                task.finished_at = None;
                let goal = GoalTaskRecord {
                    task_id: task.id.clone(),
                    objective: "replacement".into(),
                    ..Default::default()
                };
                assert_eq!(
                    self.store
                        .create_or_replace_session_goal(task, goal)
                        .await?,
                    GoalTransitionResult::Applied
                );
            }
            return Ok(());
        }
        if matches!(
            fault,
            Some(
                ScriptedFault::PauseDuringRefusalCheckpoint
                    | ScriptedFault::PauseDuringOwnBudgetCheckpoint
            )
        ) {
            self.pause(scope).await;
            return Ok(());
        }
        if !matches!(
            fault,
            Some(
                ScriptedFault::ParentPairedSpendRefusal | ScriptedFault::ParentOwnBudgetAfterTools
            )
        ) {
            anyhow::bail!("fixture cannot checkpoint unpaired or failed history");
        }
        let task = self
            .store
            .current_goal_for_session(scope.session_id())
            .await?
            .unwrap();
        assert!(self.sessions.append_exchange_is_atomic());
        self.sessions.append_exchange(
            scope.session_id(),
            &[
                ChatMessage::assistant("fixture tool call"),
                ChatMessage::tool("fixture tool result"),
            ],
        )?;
        self.script
            .lock()
            .unwrap()
            .steps
            .push(ScriptedStep::Checkpoint(task.status));
        Ok(())
    }

    async fn run_verifier(
        &mut self,
        operation: &GoalOperationScope,
        turn: GoalVerifierTurn,
    ) -> anyhow::Result<GoalVerifierResult> {
        let scope = operation.execution();
        let fault = {
            let mut script = self.script.lock().unwrap();
            script.steps.push(ScriptedStep::Verifier(turn.candidate));
            script.fault
        };
        match fault {
            Some(ScriptedFault::VerifierSpendRefusal(case)) => {
                return Err(self.spend_refusal(scope, case).await);
            }
            Some(ScriptedFault::ConversationAttribution {
                verifier_input,
                pause,
            }) => {
                self.settle_conversation_fixture(
                    &["verifier"],
                    verifier_input,
                    pause.then_some(scope),
                )
                .await?;
            }
            Some(ScriptedFault::RealCompaction { .. }) => {
                self.settle_conversation_fixture(&["verifier"], 1, None)
                    .await?;
            }
            Some(ScriptedFault::VerifierOwnBudget) => {
                let accountant = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
                    .try_with(Clone::clone)?
                    .expect("fixture requires Goal accounting");
                accountant
                    .admit(GoalOperationRequest::new("fallback", "model"))
                    .await?;
                accountant
                    .settle(GoalOperationSettlement {
                        accounting_state: GoalAccountingState::Complete,
                        issues: Vec::new(),
                        events: vec![zeroclaw_goal::accounting::GoalUsageEvent {
                            provider_ref: "fallback".into(),
                            model: "model".into(),
                            usage: zeroclaw_api::model_provider::TokenUsage {
                                input_tokens: Some(10),
                                output_tokens: Some(2),
                                cached_input_tokens: Some(0),
                                cache_creation_input_tokens: Some(0),
                                ..Default::default()
                            },
                            pricing: zeroclaw_goal::accounting::GoalUsagePricing::RateSheet,
                        }],
                    })
                    .await?;
                assert_eq!(
                    self.store
                        .update_session_goal_limits(
                            scope.task_id(),
                            scope.session_id(),
                            scope.execution_epoch(),
                            Some(1),
                            None,
                        )
                        .await?,
                    GoalTransitionResult::Applied
                );
                let error = accountant
                    .admit(GoalOperationRequest::new("fallback", "model"))
                    .await
                    .expect_err("fixture must reach its Goal limit");
                return Err(
                    zeroclaw_goal::accounting::GoalOrdinarySpendRefusal::new(error, true).into(),
                );
            }
            Some(ScriptedFault::VerifierSpendRefusalFixture) => {
                return Err(Self::ordinary_spend_refusal(true));
            }
            Some(ScriptedFault::PauseDuringVerifier) => self.pause(scope).await,
            Some(ScriptedFault::VerifierError) => anyhow::bail!("fixture verifier failed"),
            Some(ScriptedFault::PauseThenVerifierError) => {
                self.pause(scope).await;
                anyhow::bail!("fixture verifier failed");
            }
            Some(ScriptedFault::ParentAnthropic(
                AnthropicCase::CompleteHandoffStreamed
                | AnthropicCase::KnownUnbilledFallbackStreamed,
            )) => {
                let accounting = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
                    .try_with(Clone::clone)?
                    .expect("fixture requires Goal accounting");
                accounting
                    .admit(GoalOperationRequest::new("primary", "model-a"))
                    .await?;
                accounting.release_unstarted().await?;
            }
            Some(ScriptedFault::VerifierAccountingFailure) => {
                return Err(Self::accounting_error());
            }
            Some(ScriptedFault::VerifierOutcomeUnknown) => {
                self.settle_unknown(scope).await?;
                anyhow::bail!("fixture verifier interrupted");
            }
            Some(ScriptedFault::CorruptGoalAfterVerifier) => self.corrupt_goal_record(scope)?,
            Some(ScriptedFault::CorruptTaskAfterContinue) => {
                corrupt_task_record(&self.control_db, scope.task_id())?
            }
            _ => {}
        }
        Ok(GoalVerifierResult {
            response: self.script.lock().unwrap().verifiers.pop_front().unwrap(),
            attribution: None,
        })
    }

    async fn publish_goal_notice(
        &mut self,
        notice: zeroclaw_goal::GoalExecutionNotice,
    ) -> anyhow::Result<()> {
        self.script.lock().unwrap().published_notices.push(notice);
        Ok(())
    }

    async fn publish_goal_core_error(&mut self, error: &anyhow::Error) -> anyhow::Result<()> {
        if matches!(
            self.script.lock().unwrap().fault,
            Some(
                ScriptedFault::ParentSpendRefusal(SpendRefusalCase::Clean)
                    | ScriptedFault::VerifierSpendRefusal(SpendRefusalCase::Clean)
            )
        ) {
            assert_eq!(
                zeroclaw_api::turn_stop::turn_stop(error).unwrap().code,
                zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted
            );
        }
        self.script
            .lock()
            .unwrap()
            .published_core_errors
            .push(format!("{error:#}"));
        Ok(())
    }

    async fn append_parent_candidate(&mut self, candidate: String) -> anyhow::Result<()> {
        let fault = self.script.lock().unwrap().fault;
        if matches!(fault, Some(ScriptedFault::FailAppend)) {
            anyhow::bail!("fixture append failed");
        }
        let scope = self.scope.as_ref().unwrap();
        let task = self
            .store
            .current_goal_for_session(scope.session_id())
            .await?
            .unwrap();
        self.sessions
            .append(scope.session_id(), &ChatMessage::assistant(&candidate))?;
        self.script.lock().unwrap().steps.push(ScriptedStep::Append(
            candidate,
            task.status,
            task.execution_epoch,
        ));
        if matches!(fault, Some(ScriptedFault::PauseDuringAppend)) {
            self.pause(scope).await;
        }
        if matches!(fault, Some(ScriptedFault::CorruptTaskAfterAppend)) {
            corrupt_task_record(&self.control_db, scope.task_id())?;
        }
        Ok(())
    }
}

struct ScriptedAccounting;

#[async_trait]
impl GoalOperationAccounting for ScriptedAccounting {
    fn admission_guard(&self) -> anyhow::Result<zeroclaw_goal::accounting::GoalOperationGuard> {
        Ok(zeroclaw_goal::accounting::GoalOperationGuard::new(()))
    }
    async fn begin_dispatch(&self) -> anyhow::Result<zeroclaw_goal::task::GoalDispatchStart> {
        Ok(zeroclaw_goal::task::GoalDispatchStart::new(
            std::sync::Arc::new(tokio::sync::Mutex::new(()))
                .lock_owned()
                .await,
        ))
    }
    async fn admit(&self, _request: GoalOperationRequest) -> anyhow::Result<()> {
        Ok(())
    }

    async fn settle(&self, _settlement: GoalOperationSettlement) -> anyhow::Result<()> {
        Ok(())
    }

    async fn release_unstarted(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn pricing_complete(&self) -> anyhow::Result<bool> {
        Ok(true)
    }
}

struct ScriptedAccountingFactory;

impl GoalOperationAccountingFactory for ScriptedAccountingFactory {
    fn for_scope(&self, _scope: GoalExecutionScope) -> Arc<dyn GoalOperationAccounting> {
        Arc::new(ScriptedAccounting)
    }
}

struct FailingPricingFactory {
    fail_on_call: usize,
    pause_before_failure: Option<Arc<SqliteTaskStore>>,
}

struct FailingPricing {
    calls: AtomicUsize,
    fail_on_call: usize,
    pause_before_failure: Option<Arc<SqliteTaskStore>>,
    scope: GoalExecutionScope,
}

#[async_trait]
impl GoalOperationAccounting for FailingPricing {
    fn admission_guard(&self) -> anyhow::Result<zeroclaw_goal::accounting::GoalOperationGuard> {
        Ok(zeroclaw_goal::accounting::GoalOperationGuard::new(()))
    }
    async fn begin_dispatch(&self) -> anyhow::Result<zeroclaw_goal::task::GoalDispatchStart> {
        Ok(zeroclaw_goal::task::GoalDispatchStart::new(
            std::sync::Arc::new(tokio::sync::Mutex::new(()))
                .lock_owned()
                .await,
        ))
    }
    async fn admit(&self, _request: GoalOperationRequest) -> anyhow::Result<()> {
        Ok(())
    }
    async fn settle(&self, _settlement: GoalOperationSettlement) -> anyhow::Result<()> {
        Ok(())
    }
    async fn release_unstarted(&self) -> anyhow::Result<()> {
        Ok(())
    }
    async fn pricing_complete(&self) -> anyhow::Result<bool> {
        if self.calls.fetch_add(1, Ordering::SeqCst) + 1 == self.fail_on_call {
            if let Some(store) = &self.pause_before_failure {
                assert_eq!(
                    store
                        .pause_session_goal(
                            self.scope.task_id(),
                            self.scope.session_id(),
                            self.scope.execution_epoch(),
                            GoalPauseState {
                                reason: GoalPauseReason::OperatorPaused,
                                description: None,
                                blockers: Vec::new()
                            },
                        )
                        .await?,
                    GoalTransitionResult::Applied
                );
            }
            anyhow::bail!("fixture pricing ledger read failed");
        }
        Ok(true)
    }
}

impl GoalOperationAccountingFactory for FailingPricingFactory {
    fn for_scope(&self, scope: GoalExecutionScope) -> Arc<dyn GoalOperationAccounting> {
        Arc::new(FailingPricing {
            calls: AtomicUsize::new(0),
            fail_on_call: self.fail_on_call,
            pause_before_failure: self.pause_before_failure.clone(),
            scope,
        })
    }
}

struct PauseDuringPricingFactory(Arc<SqliteTaskStore>);

struct PauseDuringPricing {
    store: Arc<SqliteTaskStore>,
    scope: GoalExecutionScope,
}

#[async_trait]
impl GoalOperationAccounting for PauseDuringPricing {
    fn admission_guard(&self) -> anyhow::Result<zeroclaw_goal::accounting::GoalOperationGuard> {
        Ok(zeroclaw_goal::accounting::GoalOperationGuard::new(()))
    }
    async fn begin_dispatch(&self) -> anyhow::Result<zeroclaw_goal::task::GoalDispatchStart> {
        Ok(zeroclaw_goal::task::GoalDispatchStart::new(
            std::sync::Arc::new(tokio::sync::Mutex::new(()))
                .lock_owned()
                .await,
        ))
    }
    async fn admit(&self, _request: GoalOperationRequest) -> anyhow::Result<()> {
        Ok(())
    }

    async fn settle(&self, _settlement: GoalOperationSettlement) -> anyhow::Result<()> {
        Ok(())
    }

    async fn release_unstarted(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn pricing_complete(&self) -> anyhow::Result<bool> {
        assert_eq!(
            self.store
                .pause_session_goal(
                    self.scope.task_id(),
                    self.scope.session_id(),
                    self.scope.execution_epoch(),
                    GoalPauseState {
                        reason: GoalPauseReason::OperatorPaused,
                        description: None,
                        blockers: Vec::new(),
                    },
                )
                .await?,
            GoalTransitionResult::Applied
        );
        Ok(false)
    }
}

impl GoalOperationAccountingFactory for PauseDuringPricingFactory {
    fn for_scope(&self, scope: GoalExecutionScope) -> Arc<dyn GoalOperationAccounting> {
        Arc::new(PauseDuringPricing {
            store: Arc::clone(&self.0),
            scope,
        })
    }
}

struct EngineFixture {
    config: Config,
    runtime: GoalRuntime,
    store: Arc<SqliteTaskStore>,
    driver: Arc<ScriptedDriver>,
    scope: GoalExecutionScope,
    request: Option<zeroclaw_goal::GoalExecutionRequest>,
    session_data: PathBuf,
    // Drop both databases and their shared handles before the temporary files.
    _directory: tempfile::TempDir,
}

impl EngineFixture {
    async fn new(parents: &[&str], verifiers: &[&str], fault: Option<ScriptedFault>) -> Self {
        Self::with_ingress(parents, verifiers, fault, matrix_ingress()).await
    }

    async fn with_ingress(
        parents: &[&str],
        verifiers: &[&str],
        fault: Option<ScriptedFault>,
        ingress: GoalIngressContext,
    ) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(SqliteTaskStore::new(&directory.path().join("control")).unwrap());
        let session_data = directory.path().join("history");
        let config = valid_goal_config(true);
        let driver = Arc::new(ScriptedDriver {
            binding: GoalSessionBinding::new(ingress.session_key().clone()),
            store: Arc::clone(&store),
            sessions: Arc::new(SqliteSessionBackend::new(&session_data).unwrap()),
            script: Arc::new(StdMutex::new(ExecutionScript {
                parents: parents.iter().map(|text| (*text).to_owned()).collect(),
                verifiers: verifiers.iter().map(|text| (*text).to_owned()).collect(),
                steps: Vec::new(),
                events: Vec::new(),
                fault,
                published_core_errors: Vec::new(),
                published_notices: Vec::new(),
                provider_requests: Vec::new(),
                tool_executions: 0,
                tool_names: Vec::new(),
                nested_task_status: None,
                tree_remaining: Vec::new(),
            })),
            control_db: directory.path().join("control/control_plane.db"),
            ledger_file: directory.path().join("state/costs.jsonl"),
        });
        let runtime = GoalRuntime::new(store.clone() as Arc<dyn GoalTaskRegistry>);
        let (_, request) = runtime
            .submit(
                &host_settings(&config),
                ingress,
                driver.clone(),
                GoalCommand::Start {
                    paused: false,
                    budget: zeroclaw_commands::goal::GoalBudgetSelection::Limits(
                        zeroclaw_commands::goal::GoalBudgetLimits {
                            token_limit: Some(100),
                            cost_limit_usd: None,
                        },
                    ),
                    objective: "finish the bounded task".into(),
                },
            )
            .await
            .unwrap()
            .into_parts();
        let request = request.unwrap();
        let scope = request.scope().clone();
        Self {
            config,
            runtime,
            store,
            driver,
            scope,
            request: Some(request),
            session_data,
            _directory: directory,
        }
    }

    async fn run(&mut self) -> anyhow::Result<zeroclaw_goal::GoalExecutionOutcome> {
        self.run_with_factory(Arc::new(ScriptedAccountingFactory))
            .await
    }

    async fn run_with_factory(
        &mut self,
        factory: Arc<dyn GoalOperationAccountingFactory>,
    ) -> anyhow::Result<zeroclaw_goal::GoalExecutionOutcome> {
        self.run_at_checkpoint(factory, GoalParentTurnCheckpoint::new())
            .await
    }

    async fn run_at_checkpoint(
        &mut self,
        factory: Arc<dyn GoalOperationAccountingFactory>,
        checkpoint: GoalParentTurnCheckpoint,
    ) -> anyhow::Result<zeroclaw_goal::GoalExecutionOutcome> {
        // The engine resolves settings from a live handle at acquisition.
        let live = LiveConfig::new(self.config.clone());
        let source = GoalHostSettingsSource::new(live.handle(), 42, "test-boot")?;
        self.runtime
            .execution_engine(factory)
            .run(&source, self.request.take().unwrap(), checkpoint)
            .await
    }

    async fn task(&self) -> TaskRecord {
        self.store
            .current_goal_for_session(self.scope.session_id())
            .await
            .unwrap()
            .unwrap()
    }

    async fn reason(&self) -> Option<String> {
        self.store
            .terminal_reason_for_session_goal(self.scope.task_id(), self.scope.session_id())
            .await
            .unwrap()
    }

    fn steps(&self) -> Vec<ScriptedStep> {
        self.driver.script.lock().unwrap().steps.clone()
    }

    fn history(&self) -> Vec<(String, String)> {
        // A separate backend handle proves the transcript is not only a cache.
        SqliteSessionBackend::new(&self.session_data)
            .unwrap()
            .try_load(self.scope.session_id())
            .unwrap()
            .into_iter()
            .map(|message| (message.role, message.content))
            .collect()
    }

    fn cost_records(&self) -> Vec<zeroclaw_config::cost::types::CostRecord> {
        std::fs::read_to_string(&self.driver.ledger_file)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn raw_status_and_reason(&self) -> (String, Option<String>) {
        let (status, reason, _) = raw_task_state(&self.driver.control_db, self.scope.task_id());
        (status, reason)
    }

    fn reject_status_write(&self, status: &str) {
        assert!(matches!(status, "completed" | "paused"));
        let sql = format!(
            "CREATE TRIGGER reject_fixture_status BEFORE UPDATE OF status ON tasks \
             WHEN NEW.status = '{status}' BEGIN \
             SELECT RAISE(ABORT, 'fixture status write failed'); END"
        );
        rusqlite::Connection::open(&self.driver.control_db)
            .unwrap()
            .execute_batch(&sql)
            .unwrap();
    }
}

mod supervisor_error_contract {
    use super::*;
    use std::sync::Weak;
    use tokio::sync::Semaphore;

    #[derive(Clone, Copy)]
    enum HeldTurn {
        Parent,
        Verifier,
        AfterParent,
    }

    struct HeldDriver {
        refuse_acquisition: Mutex<Option<Arc<WorkerFailure>>>,
        inner: Arc<ScriptedDriver>,
        turn: HeldTurn,
        entered: Arc<Semaphore>,
        release: Arc<Semaphore>,
        accounting: Option<GoalAccountingState>,
        command: Arc<tokio::sync::Mutex<()>>,
        binds: AtomicUsize,
        hold_rebind: AtomicBool,
        deny_bind: AtomicBool,
        rebind_entered: Semaphore,
        release_rebind: Semaphore,
    }

    struct HeldLease {
        inner: Box<dyn GoalSessionExecutionLease>,
        store: Arc<SqliteTaskStore>,
        turn: HeldTurn,
        entered: Arc<Semaphore>,
        release: Arc<Semaphore>,
        accounting: Option<GoalAccountingState>,
    }

    #[async_trait]
    impl GoalSessionDriver for HeldDriver {
        fn session_key(&self) -> &GoalSessionKey {
            self.inner.session_key()
        }

        async fn bind(&self, _ingress: &GoalIngressContext) -> anyhow::Result<GoalSessionLease> {
            if self.deny_bind.load(Ordering::SeqCst) {
                anyhow::bail!("fixture session revoked");
            }
            let ordinal = self.binds.fetch_add(1, Ordering::SeqCst) + 1;
            let command = self.command.clone().lock_owned().await;
            if ordinal == 2 && self.hold_rebind.load(Ordering::SeqCst) {
                self.rebind_entered.add_permits(1);
                self.release_rebind.acquire().await.unwrap().forget();
            }
            Ok(GoalSessionLease::new(self.inner.binding.clone(), command))
        }

        async fn acquire_execution(
            &self,
            ingress: &GoalIngressContext,
            scope: &GoalExecutionScope,
            checkpoint: &GoalParentTurnCheckpoint,
        ) -> anyhow::Result<Box<dyn GoalSessionExecutionLease>> {
            let refusal = self.refuse_acquisition.lock().unwrap().take();
            if let Some(fault) = refusal {
                fault.entered.notify_one();
                fault.release.notified().await;
                anyhow::bail!("fixture acquisition refused");
            }
            Ok(Box::new(HeldLease {
                inner: self
                    .inner
                    .acquire_execution(ingress, scope, checkpoint)
                    .await?,
                store: self.inner.store.clone(),
                turn: self.turn,
                entered: self.entered.clone(),
                release: self.release.clone(),
                accounting: self.accounting,
            }))
        }
    }

    #[async_trait]
    impl GoalSessionExecutionLease for HeldLease {
        fn session_key(&self) -> &GoalSessionKey {
            self.inner.session_key()
        }

        async fn canonical_history(
            &mut self,
            input: &zeroclaw_goal::control::GoalParentTurnInput,
        ) -> anyhow::Result<Vec<ChatMessage>> {
            self.inner.canonical_history(input).await
        }

        async fn append_resume_response(&mut self, response: String) -> anyhow::Result<()> {
            self.inner.append_resume_response(response).await
        }

        async fn append_parent_candidate(&mut self, candidate: String) -> anyhow::Result<()> {
            self.inner.append_parent_candidate(candidate).await
        }

        async fn run_parent_turn(
            &mut self,
            operation: &GoalOperationScope,
            turn: GoalParentTurn,
        ) -> anyhow::Result<GoalParentTurnResult> {
            let scope = operation.execution();
            if self.accounting.is_some() {
                assert_eq!(
                    self.store
                        .admit_pending_operation(
                            scope.task_id(),
                            scope.session_id(),
                            scope.execution_epoch(),
                            "held-operation",
                        )
                        .await?,
                    GoalTransitionResult::Applied
                );
            }
            if matches!(self.turn, HeldTurn::Parent) {
                self.entered.add_permits(1);
                self.release.acquire().await.unwrap().forget();
            }
            if let Some(state) = self.accounting
                && state != GoalAccountingState::OutcomeUnknown
            {
                assert_eq!(
                    self.store
                        .settle_pending_operation(
                            scope.task_id(),
                            scope.session_id(),
                            scope.execution_epoch(),
                            "held-operation",
                            state,
                        )
                        .await?,
                    GoalTransitionResult::Applied
                );
            }
            let result = self.inner.run_parent_turn(operation, turn).await;
            if matches!(self.turn, HeldTurn::AfterParent) {
                self.entered.add_permits(1);
                self.release.acquire().await.unwrap().forget();
            }
            result
        }

        async fn checkpoint_refused_parent_turn(
            &mut self,
            scope: &GoalExecutionScope,
        ) -> anyhow::Result<()> {
            self.inner.checkpoint_refused_parent_turn(scope).await
        }

        async fn run_verifier(
            &mut self,
            operation: &GoalOperationScope,
            turn: GoalVerifierTurn,
        ) -> anyhow::Result<GoalVerifierResult> {
            if matches!(self.turn, HeldTurn::Verifier) {
                self.entered.add_permits(1);
                self.release.acquire().await.unwrap().forget();
            }
            self.inner.run_verifier(operation, turn).await
        }

        async fn publish_goal_notice(
            &mut self,
            notice: zeroclaw_goal::GoalExecutionNotice,
        ) -> anyhow::Result<()> {
            self.inner.publish_goal_notice(notice).await
        }

        async fn publish_goal_core_error(&mut self, error: &anyhow::Error) -> anyhow::Result<()> {
            self.inner.publish_goal_core_error(error).await
        }
    }

    type ResumeAtProjection = Mutex<Option<(Weak<GoalExecutionSupervisor>, GoalExecutionScope)>>;

    struct ReplaceDuringCancelDrain {
        supervisor: Weak<GoalExecutionSupervisor>,
        scope: GoalExecutionScope,
        config: Config,
        driver: Arc<HeldDriver>,
        released: AtomicBool,
        replacement: Mutex<Option<String>>,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum MissingCompletionPausePoint {
        ExtensionRead,
        FailureWrite,
    }

    struct PauseDuringMissingCompletion {
        scope: GoalExecutionScope,
        point: MissingCompletionPausePoint,
        applied: AtomicBool,
    }

    struct HoldLifecycleProjection {
        scope: GoalExecutionScope,
        status: TaskStatus,
        extension_read: AtomicBool,
        captured: AtomicBool,
        snapshot_ready: Notify,
        release_snapshot: Notify,
    }

    tokio::task_local! {
        // Scope the injection to the cancel drainer, not the separately
        // spawned worker that also reads the task and extension as it settles.
        static CANCEL_DRAIN_REPLACEMENT: Arc<ReplaceDuringCancelDrain>;
        static MISSING_COMPLETION_PAUSE: Arc<PauseDuringMissingCompletion>;
        static ADMISSION_PROJECTION_HELD: Arc<Notify>;
        static HOLD_LIFECYCLE_PROJECTION: Arc<HoldLifecycleProjection>;
        static RESTART_READ_FAILURE: Arc<Notify>;
    }

    // The worker runs in a separate task. Hold its objective lookup so the
    // test can commit a competing transition before the worker rechecks.
    #[derive(Default)]
    struct WorkerFailure {
        gap_read: Mutex<Option<GapRead>>,
        fail_objective: AtomicBool,
        entered: Notify,
        release: Notify,
        fail_recheck: AtomicBool,
        fail_write: AtomicBool,
        writes: AtomicUsize,
        write_finished: Notify,
    }

    struct GapRead {
        script: Arc<StdMutex<ExecutionScript>>,
        steps: usize,
        remaining: usize,
        hold: bool,
    }

    impl WorkerFailure {
        fn take_gap_read(&self) -> Option<bool> {
            let mut armed = self.gap_read.lock().unwrap();
            let gap = armed.as_mut()?;
            if gap.script.lock().unwrap().steps.len() != gap.steps {
                return None;
            }
            gap.remaining -= 1;
            if gap.remaining > 0 {
                return None;
            }
            armed.take().map(|gap| gap.hold)
        }

        fn registry(self: &Arc<Self>, store: Arc<SqliteTaskStore>) -> Arc<ProjectionRaceRegistry> {
            Arc::new(ProjectionRaceRegistry {
                store,
                resume: Arc::new(ResumeAtProjection::default()),
                admission_cleanup: None,
                worker_failure: Some(self.clone()),
            })
        }
    }

    struct ProjectionRaceRegistry {
        worker_failure: Option<Arc<WorkerFailure>>,
        store: Arc<SqliteTaskStore>,
        resume: Arc<ResumeAtProjection>,
        admission_cleanup: Option<Arc<Notify>>,
    }

    impl ProjectionRaceRegistry {
        async fn pause_during_missing_completion(
            &self,
            task_id: &str,
            point: MissingCompletionPausePoint,
        ) -> anyhow::Result<()> {
            let Ok(hook) = MISSING_COMPLETION_PAUSE.try_with(Arc::clone) else {
                return Ok(());
            };
            if hook.point != point
                || hook.scope.task_id() != task_id
                || hook.applied.swap(true, Ordering::SeqCst)
            {
                return Ok(());
            }
            let scope = &hook.scope;
            let running = self
                .store
                .current_goal_for_session(scope.session_id())
                .await?
                .unwrap();
            assert_eq!(running.id, task_id);
            assert_eq!(running.status, TaskStatus::Running);
            assert_eq!(running.execution_epoch, scope.execution_epoch());
            assert_eq!(
                self.store
                    .pause_session_goal(
                        task_id,
                        scope.session_id(),
                        scope.execution_epoch(),
                        GoalPauseState {
                            reason: GoalPauseReason::OperatorPaused,
                            description: None,
                            blockers: Vec::new(),
                        },
                    )
                    .await?,
                GoalTransitionResult::Applied
            );
            Ok(())
        }

        async fn replace_during_cancel_drain(
            &self,
            task: &TaskRecord,
            hook: &ReplaceDuringCancelDrain,
        ) -> anyhow::Result<()> {
            if task.id != hook.scope.task_id()
                || task.status != TaskStatus::Cancelled
                || hook.replacement.lock().unwrap().is_some()
            {
                return Ok(());
            }
            assert_eq!(
                Some(task.execution_epoch),
                hook.scope.execution_epoch().checked_add(1)
            );
            assert!(
                hook.supervisor
                    .upgrade()
                    .unwrap()
                    .owns_scope(&hook.scope)
                    .await
            );
            let goal = self.store.get_goal_task(&task.id).await?.unwrap();
            if goal.pending_call_id.is_some() {
                // The pre-drain read must see the operation still admitted.
                // Only now release the worker to settle and report completion.
                assert_eq!(goal.pending_call_epoch, Some(hook.scope.execution_epoch()));
                assert!(!hook.released.swap(true, Ordering::SeqCst));
                hook.driver.release.add_permits(1);
                return Ok(());
            }
            assert!(hook.released.load(Ordering::SeqCst));
            assert!(goal.pending_call_epoch.is_none());
            assert_eq!(goal.accounting_state, GoalAccountingState::Complete);

            // The drainer has captured the settled Cancelled task but not
            // its extension. Same-owner Start removes both predecessor rows.
            let id =
                replace_cancelled(&hook.config, hook.driver.clone(), self.store.clone()).await?;
            *hook.replacement.lock().unwrap() = Some(id);
            Ok(())
        }
    }

    #[async_trait]
    impl GoalTaskRegistry for ProjectionRaceRegistry {
        async fn current_goal_for_session(
            &self,
            session_id: &str,
        ) -> anyhow::Result<Option<TaskRecord>> {
            if let Some(fault) = &self.worker_failure
                && fault.fail_recheck.swap(false, Ordering::SeqCst)
            {
                anyhow::bail!("fixture lifecycle read failed");
            }
            if let Some(fault) = &self.worker_failure
                && let Some(hold) = fault.take_gap_read()
            {
                if !hold {
                    anyhow::bail!("fixture lifecycle read failed");
                }
                fault.entered.notify_one();
                fault.release.notified().await;
            }
            if let Ok(entered) = RESTART_READ_FAILURE.try_with(Arc::clone) {
                entered.notify_one();
                anyhow::bail!("fixture restart registry read failed");
            }
            let current = self.store.current_goal_for_session(session_id).await?;
            if let Some(task) = &current
                && let Ok(hook) = HOLD_LIFECYCLE_PROJECTION.try_with(Arc::clone)
                && task.id == hook.scope.task_id()
                && task.status == hook.status
                && hook.scope.execution_epoch().checked_add(1) == Some(task.execution_epoch)
                && hook.extension_read.load(Ordering::SeqCst)
                && !hook.captured.swap(true, Ordering::SeqCst)
            {
                // Hold only the recheck after the extension read. The ordinary
                // drainer runs outside this task-local scope and sees live rows.
                hook.snapshot_ready.notify_one();
                hook.release_snapshot.notified().await;
            }
            let armed = self.resume.lock().unwrap().clone();
            if let (Some(task), Some((supervisor, scope))) = (&current, armed)
                && task.id == scope.task_id()
                && task.status == TaskStatus::Paused
                && scope.execution_epoch().checked_add(1) == Some(task.execution_epoch)
                && !supervisor.upgrade().unwrap().owns_scope(&scope).await
            {
                // Earlier reads still see the predecessor owned by the supervisor.
                // This read has captured the paused task for the final response, but
                // its extension has not been loaded yet. Commit the real guarded
                // Resume before allowing that response read to proceed.
                assert!(self.resume.lock().unwrap().take().is_some());
                assert_eq!(
                    self.store
                        .resume_session_goal(
                            &task.id,
                            session_id,
                            task.execution_epoch,
                            task.owner_pid,
                            &task.owner_boot_id,
                        )
                        .await?,
                    GoalTransitionResult::Applied
                );
            }
            if let Some(task) = &current
                && let Ok(hook) = CANCEL_DRAIN_REPLACEMENT.try_with(Arc::clone)
            {
                self.replace_during_cancel_drain(task, &hook).await?;
            }
            Ok(current)
        }

        async fn get_goal_task(&self, task_id: &str) -> anyhow::Result<Option<GoalTaskRecord>> {
            if let Some(fault) = &self.worker_failure
                && fault.fail_objective.swap(false, Ordering::SeqCst)
            {
                fault.entered.notify_one();
                fault.release.notified().await;
                anyhow::bail!("fixture objective lookup failed");
            }
            if let Ok(entered) = ADMISSION_PROJECTION_HELD.try_with(Arc::clone) {
                // The Start CAS returned Applied; the first projection read
                // will not finish until the test drops the submission future.
                entered.notify_one();
                return std::future::pending().await;
            }
            // Within public drain, the first extension read is classification;
            // the spawned worker cannot inherit this test's task-local hook.
            self.pause_during_missing_completion(
                task_id,
                MissingCompletionPausePoint::ExtensionRead,
            )
            .await?;
            let goal = self.store.get_goal_task(task_id).await?;
            if let Ok(hook) = HOLD_LIFECYCLE_PROJECTION.try_with(Arc::clone)
                && task_id == hook.scope.task_id()
                && goal.as_ref().is_some_and(|goal| {
                    goal.pending_call_epoch == Some(hook.scope.execution_epoch())
                })
            {
                hook.extension_read.store(true, Ordering::SeqCst);
            }
            Ok(goal)
        }

        async fn create_or_replace_session_goal(
            &self,
            task: TaskRecord,
            goal: GoalTaskRecord,
        ) -> anyhow::Result<GoalTransitionResult> {
            self.store.create_or_replace_session_goal(task, goal).await
        }

        async fn pause_session_goal(
            &self,
            task_id: &str,
            session_id: &str,
            expected_epoch: i64,
            pause: GoalPauseState,
        ) -> anyhow::Result<GoalTransitionResult> {
            let admission_cleanup = pause.reason == GoalPauseReason::ExternalDependency;
            let transition = self
                .store
                .pause_session_goal(task_id, session_id, expected_epoch, pause)
                .await?;
            if admission_cleanup
                && transition == GoalTransitionResult::Applied
                && let Some(cleanup) = &self.admission_cleanup
            {
                cleanup.notify_one();
            }
            Ok(transition)
        }

        async fn terminal_reason_for_session_goal(
            &self,
            task_id: &str,
            session_id: &str,
        ) -> anyhow::Result<Option<String>> {
            self.store
                .terminal_reason_for_session_goal(task_id, session_id)
                .await
        }

        async fn finish_session_goal(
            &self,
            task_id: &str,
            session_id: &str,
            expected_epoch: i64,
            status: TaskStatus,
            error: Option<String>,
        ) -> anyhow::Result<GoalTransitionResult> {
            if status == TaskStatus::Failed {
                if let Some(fault) = &self.worker_failure {
                    fault.writes.fetch_add(1, Ordering::SeqCst);
                    if fault.fail_write.swap(false, Ordering::SeqCst) {
                        fault.write_finished.notify_one();
                        anyhow::bail!("fixture failure write rejected");
                    }
                }
                self.pause_during_missing_completion(
                    task_id,
                    MissingCompletionPausePoint::FailureWrite,
                )
                .await?;
            }
            let result = self
                .store
                .finish_session_goal(task_id, session_id, expected_epoch, status, error)
                .await;
            if status == TaskStatus::Failed
                && let Some(fault) = &self.worker_failure
            {
                fault.write_finished.notify_one();
            }
            result
        }

        async fn latest_active_goal_for_agent(
            &self,
            _agent: &str,
        ) -> anyhow::Result<Option<TaskRecord>> {
            panic!("unexpected legacy agent lookup")
        }

        async fn latest_active_goal_for_context(
            &self,
            _agent: &str,
            _originator_route: Option<&str>,
            _principal_id: Option<&str>,
        ) -> anyhow::Result<Option<TaskRecord>> {
            panic!("unexpected legacy context lookup")
        }

        async fn latest_active_goal_id_for_context(
            &self,
            _agent: &str,
            _originator_route: Option<&str>,
            _principal_id: Option<&str>,
        ) -> anyhow::Result<Option<String>> {
            panic!("unexpected legacy context-id lookup")
        }

        async fn update_goal_limits(
            &self,
            _task_id: &str,
            _token_limit: Option<u64>,
            _cost_limit_usd: Option<f64>,
        ) -> anyhow::Result<()> {
            panic!("unexpected legacy limits update")
        }

        async fn update_goal_pause(
            &self,
            _task_id: &str,
            _pause: Option<GoalPauseState>,
        ) -> anyhow::Result<()> {
            panic!("unexpected legacy pause update")
        }

        async fn set_continuation_context(
            &self,
            _task_id: &str,
            _context: Option<TaskContinuationContext>,
        ) -> anyhow::Result<()> {
            panic!("unexpected continuation update")
        }

        async fn get_continuation_context(
            &self,
            _task_id: &str,
        ) -> anyhow::Result<Option<TaskContinuationContext>> {
            panic!("unexpected continuation lookup")
        }

        async fn begin_operation_dispatch(
            &self,
            _task_id: &str,
            _session_id: &str,
            _expected_epoch: i64,
            _pending_call_id: &str,
        ) -> anyhow::Result<Option<zeroclaw_goal::task::GoalDispatchStart>> {
            panic!("unexpected provider dispatch")
        }

        async fn resume_session_goal(
            &self,
            _task_id: &str,
            _session_id: &str,
            _expected_epoch: i64,
            _owner_pid: u32,
            _owner_boot_id: &str,
        ) -> anyhow::Result<GoalTransitionResult> {
            panic!("the concurrent writer must use the underlying durable store")
        }

        async fn admit_pending_operation(
            &self,
            _task_id: &str,
            _session_id: &str,
            _expected_epoch: i64,
            _pending_call_id: &str,
        ) -> anyhow::Result<GoalTransitionResult> {
            panic!("unexpected provider operation admission")
        }

        async fn settle_pending_operation(
            &self,
            _task_id: &str,
            _session_id: &str,
            _admitted_epoch: i64,
            _pending_call_id: &str,
            _accounting_state: GoalAccountingState,
        ) -> anyhow::Result<GoalTransitionResult> {
            panic!("unexpected provider operation settlement")
        }

        async fn update_session_goal_limits(
            &self,
            _task_id: &str,
            _session_id: &str,
            _expected_epoch: i64,
            _token_limit: Option<u64>,
            _cost_limit_usd: Option<f64>,
        ) -> anyhow::Result<GoalTransitionResult> {
            panic!("unexpected limits update")
        }

        async fn delete_session_goal(
            &self,
            _task_id: &str,
            _session_id: &str,
            _expected_epoch: i64,
        ) -> anyhow::Result<GoalTransitionResult> {
            panic!("unexpected goal deletion")
        }
    }

    struct Fixture {
        config: Config,
        live: LiveConfig,
        source: GoalHostSettingsSource,
        store: Arc<SqliteTaskStore>,
        driver: Arc<HeldDriver>,
        supervisor: Arc<GoalExecutionSupervisor>,
        scope: GoalExecutionScope,
        started: Option<zeroclaw_goal::GoalExecutionSubmission>,
        _directory: TempDir,
    }

    impl Fixture {
        async fn new(
            turn: HeldTurn,
            fault: ScriptedFault,
            accounting: Option<GoalAccountingState>,
        ) -> Self {
            Self::new_with_real_accounting(turn, fault, accounting, false).await
        }

        async fn new_with_real_accounting(
            turn: HeldTurn,
            fault: ScriptedFault,
            accounting: Option<GoalAccountingState>,
            real_accounting: bool,
        ) -> Self {
            Self::new_with_registry(turn, Some(fault), accounting, real_accounting, |store| {
                store
            })
            .await
        }

        async fn new_with_registry(
            turn: HeldTurn,
            fault: Option<ScriptedFault>,
            accounting: Option<GoalAccountingState>,
            real_accounting: bool,
            registry: impl FnOnce(Arc<SqliteTaskStore>) -> Arc<dyn GoalTaskRegistry>,
        ) -> Self {
            let directory = TempDir::new().unwrap();
            let store = Arc::new(SqliteTaskStore::new(&directory.path().join("control")).unwrap());
            let config = valid_goal_config(true);
            let ingress = matrix_ingress();
            let inner = Arc::new(ScriptedDriver {
                binding: GoalSessionBinding::new(ingress.session_key().clone()),
                store: store.clone(),
                sessions: Arc::new(
                    SqliteSessionBackend::new(&directory.path().join("history")).unwrap(),
                ),
                script: Arc::new(StdMutex::new(ExecutionScript {
                    parents: VecDeque::from(["candidate".to_owned()]),
                    verifiers: VecDeque::from([SCRIPTED_COMPLETE.to_owned()]),
                    steps: Vec::new(),
                    events: Vec::new(),
                    fault,
                    published_core_errors: Vec::new(),
                    published_notices: Vec::new(),
                    provider_requests: Vec::new(),
                    tool_executions: 0,
                    tool_names: Vec::new(),
                    nested_task_status: None,
                    tree_remaining: Vec::new(),
                })),
                control_db: directory.path().join("control/control_plane.db"),
                ledger_file: directory.path().join("state/costs.jsonl"),
            });
            let driver = Arc::new(HeldDriver {
                refuse_acquisition: Mutex::default(),
                inner,
                turn,
                entered: Arc::new(Semaphore::new(0)),
                release: Arc::new(Semaphore::new(0)),
                accounting,
                command: Arc::new(tokio::sync::Mutex::new(())),
                binds: AtomicUsize::new(0),
                hold_rebind: AtomicBool::new(false),
                deny_bind: AtomicBool::new(false),
                rebind_entered: Semaphore::new(0),
                release_rebind: Semaphore::new(0),
            });
            let runtime = GoalRuntime::new(registry(store.clone()));
            let factory: Arc<dyn GoalOperationAccountingFactory> = if real_accounting {
                let tracker = Arc::new(
                    zeroclaw_config::cost::CostTracker::new(
                        zeroclaw_config::schema::CostConfig::default(),
                        directory.path(),
                    )
                    .unwrap(),
                );
                let rates = std::collections::HashMap::from([
                    ("model.input".to_owned(), 1.0),
                    ("model.output".to_owned(), 2.0),
                ]);
                let pricer = Arc::new(
                    zeroclaw_runtime::goal_accounting::ModelProviderGoalUsagePricer::new(Arc::new(
                        std::collections::HashMap::from([("primary".to_owned(), rates)]),
                    )),
                );
                Arc::new(
                    zeroclaw_runtime::goal_accounting::RuntimeGoalOperationAccountingFactory::new(
                        store.clone() as Arc<dyn GoalTaskRegistry>,
                        tracker,
                        "main",
                        pricer,
                    )
                    .unwrap(),
                )
            } else {
                Arc::new(ScriptedAccountingFactory)
            };
            let supervisor = Arc::new(GoalExecutionSupervisor::new(Arc::new(
                runtime.execution_engine(factory),
            )));
            let live = LiveConfig::new(config.clone());
            let source = GoalHostSettingsSource::new(live.handle(), 42, "test-boot").unwrap();
            let started = supervisor
                .submit(
                    &host_settings(&config),
                    ingress,
                    driver.clone(),
                    GoalCommand::Start {
                        paused: false,
                        budget: zeroclaw_commands::goal::GoalBudgetSelection::Limits(
                            zeroclaw_commands::goal::GoalBudgetLimits {
                                token_limit: Some(100),
                                cost_limit_usd: None,
                            },
                        ),
                        objective: "finish the bounded task".into(),
                    },
                )
                .await
                .unwrap();
            let task = store
                .current_goal_for_session(&driver.session_key().durable_id())
                .await
                .unwrap()
                .unwrap();
            let scope =
                GoalExecutionScope::new(task.id, task.session_id.unwrap(), task.execution_epoch)
                    .unwrap();
            Self {
                config,
                live,
                source,
                store,
                driver,
                supervisor,
                scope,
                started: Some(started),
                _directory: directory,
            }
        }

        async fn start(&mut self) {
            self.supervisor
                .launch_after_response(&self.source, &mut self.started.take().unwrap())
                .await
                .unwrap();
            timeout(Duration::from_secs(1), self.driver.entered.acquire())
                .await
                .unwrap()
                .unwrap()
                .forget();
        }

        async fn task(&self) -> TaskRecord {
            self.store
                .current_goal_for_session(self.scope.session_id())
                .await
                .unwrap()
                .unwrap()
        }

        async fn pause(&self) -> zeroclaw_goal::GoalExecutionSubmission {
            let pause = self
                .supervisor
                .submit(
                    &host_settings(&self.config),
                    matrix_ingress(),
                    self.driver.clone(),
                    GoalCommand::Pause { immediate: true },
                )
                .await
                .unwrap();
            assert!(matches!(
                pause.response(),
                GoalResponse::TransitionPending(zeroclaw_goal::GoalPendingAction::Pause)
            ));
            pause
        }

        async fn reason(&self) -> Option<String> {
            self.store
                .terminal_reason_for_session_goal(self.scope.task_id(), self.scope.session_id())
                .await
                .unwrap()
        }

        async fn goal(&self) -> GoalTaskRecord {
            self.store
                .get_goal_task(self.scope.task_id())
                .await
                .unwrap()
                .unwrap()
        }

        async fn enable_cost_limit(&self) {
            assert_eq!(
                self.store
                    .update_session_goal_limits(
                        self.scope.task_id(),
                        self.scope.session_id(),
                        self.scope.execution_epoch(),
                        Some(100),
                        Some(1.0),
                    )
                    .await
                    .unwrap(),
                GoalTransitionResult::Applied
            );
        }

        async fn start_replacement(&self) -> zeroclaw_goal::GoalExecutionSubmission {
            self.supervisor
                .submit(
                    &host_settings(&self.config),
                    matrix_ingress(),
                    self.driver.clone(),
                    GoalCommand::Start {
                        paused: false,
                        budget: zeroclaw_commands::goal::GoalBudgetSelection::Limits(
                            zeroclaw_commands::goal::GoalBudgetLimits {
                                token_limit: Some(100),
                                cost_limit_usd: None,
                            },
                        ),
                        objective: "replacement goal".into(),
                    },
                )
                .await
                .unwrap()
        }

        fn intent_states(&self) -> Vec<(String, Option<String>)> {
            let connection = rusqlite::Connection::open_with_flags(
                self._directory.path().join("control/control_plane.db"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let mut statement = connection
                .prepare(
                    "SELECT state, outcome_reason FROM goal_control_intents
                 WHERE task_id = ?1 AND session_id = ?2 ORDER BY intent_id",
                )
                .unwrap();
            statement
                .query_map(
                    rusqlite::params![self.scope.task_id(), self.scope.session_id()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        }
    }

    #[tokio::test]
    async fn supervisor_dropped_start_settles_durable_epoch_while_projection_is_blocked() {
        let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
        let projection_entered = Arc::new(Notify::new());
        let cleanup = Arc::new(Notify::new());
        let runtime = GoalRuntime::new(Arc::new(ProjectionRaceRegistry {
            store: store.clone(),
            resume: Arc::new(ResumeAtProjection::default()),
            admission_cleanup: Some(cleanup.clone()),
            worker_failure: None,
        }));
        let supervisor = GoalExecutionSupervisor::new(Arc::new(
            runtime.execution_engine(Arc::new(ScriptedAccountingFactory)),
        ));
        let config = valid_goal_config(true);
        let settings = host_settings(&config);
        let ingress = matrix_ingress();
        let session_id = ingress.session_key().durable_id();
        let driver = recording_driver(&ingress);
        let mut submit = Box::pin(ADMISSION_PROJECTION_HELD.scope(
            projection_entered.clone(),
            supervisor.submit(
                &settings,
                ingress,
                driver.clone(),
                GoalCommand::Start {
                    paused: false,
                    budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                    objective: "finish the bounded task".into(),
                },
            ),
        ));
        timeout(Duration::from_secs(1), async {
            tokio::select! {
                result = &mut submit => panic!("submission escaped the projection gate: {result:?}"),
                () = projection_entered.notified() => {},
            }
        })
        .await
        .expect("supervised Start never entered its post-commit projection");
        let admitted = store
            .current_goal_for_session(&session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(admitted.status, TaskStatus::Running);
        assert_eq!(admitted.execution_epoch, 1);

        drop(submit);
        timeout(Duration::from_secs(1), cleanup.notified())
            .await
            .expect("dropping the projection future must settle the admitted epoch");
        let settled = store
            .current_goal_for_session(&session_id)
            .await
            .unwrap()
            .unwrap();
        let goal = store.get_goal_task(&admitted.id).await.unwrap().unwrap();
        assert_eq!(settled.id, admitted.id);
        assert_eq!(settled.status, TaskStatus::Paused);
        assert_eq!(settled.execution_epoch, admitted.execution_epoch + 1);
        assert_eq!(goal.pause_reason, Some(GoalPauseReason::ExternalDependency));
        assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
        assert!(goal.pending_call_id.is_none());
        assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);
    }

    async fn fenced_pause_projection(
        resume_between_reads: bool,
    ) -> (Fixture, Option<GoalResponse>) {
        let resume = Arc::new(ResumeAtProjection::default());
        let mut fixture =
            Fixture::new_with_registry(HeldTurn::Parent, None, None, false, |store| {
                Arc::new(ProjectionRaceRegistry {
                    store,
                    resume: Arc::clone(&resume),
                    admission_cleanup: None,
                    worker_failure: None,
                })
            })
            .await;
        fixture.start().await;
        let mut pause = fixture.pause().await;
        if resume_between_reads {
            *resume.lock().unwrap() =
                Some((Arc::downgrade(&fixture.supervisor), fixture.scope.clone()));
        }
        fixture.driver.release.add_permits(1);
        let response = fixture
            .supervisor
            .launch_after_response(&fixture.source, &mut pause)
            .await
            .unwrap();
        assert!(resume.lock().unwrap().is_none(), "Resume hook did not fire");
        assert!(!fixture.supervisor.owns_scope(&fixture.scope).await);
        (fixture, response)
    }

    #[tokio::test]
    async fn supervisor_fenced_pause_projection_preserves_stable_pause() {
        let (fixture, response) = fenced_pause_projection(false).await;
        let Some(GoalResponse::Paused(projection)) = response else {
            panic!("stable pause must project after predecessor drain: {response:?}");
        };
        assert_eq!(projection.task_id, fixture.scope.task_id());
        assert_eq!(projection.status, TaskStatus::Paused);
        assert_eq!(
            projection.execution_epoch,
            fixture.scope.execution_epoch() + 1
        );
        assert_eq!(
            projection.pause_reason,
            Some(GoalPauseReason::OperatorPaused)
        );
        assert!(projection.resumable);
    }

    #[tokio::test]
    async fn supervisor_fenced_pause_projection_omits_superseded_resume() {
        let (fixture, response) = fenced_pause_projection(true).await;
        let resumed = fixture.task().await;
        assert_eq!(resumed.id, fixture.scope.task_id());
        assert_eq!(resumed.status, TaskStatus::Running);
        assert_eq!(resumed.execution_epoch, fixture.scope.execution_epoch() + 2);
        assert_eq!(fixture.goal().await.pause_reason, None);
        assert!(
            response.is_none(),
            "the superseded pause must not be projected with resumed extension data: {response:?}"
        );
    }

    async fn assert_lifecycle_receipt_survives_projection_race(
        command: GoalCommand,
        action: zeroclaw_goal::GoalPendingAction,
        transition_status: TaskStatus,
        final_status: TaskStatus,
        revoked: bool,
        disabled: bool,
    ) {
        let mut fixture = Fixture::new_with_registry(
            HeldTurn::Parent,
            Some(ScriptedFault::ParentError),
            Some(GoalAccountingState::Missing),
            false,
            |store| {
                Arc::new(ProjectionRaceRegistry {
                    store,
                    resume: Arc::new(ResumeAtProjection::default()),
                    admission_cleanup: None,
                    worker_failure: None,
                })
            },
        )
        .await;
        fixture.start().await;
        let hook = Arc::new(HoldLifecycleProjection {
            scope: fixture.scope.clone(),
            status: transition_status,
            extension_read: AtomicBool::new(false),
            captured: AtomicBool::new(false),
            snapshot_ready: Notify::new(),
            release_snapshot: Notify::new(),
        });
        let settings = host_settings(&fixture.config);
        let submit = HOLD_LIFECYCLE_PROJECTION.scope(
            hook.clone(),
            fixture
                .supervisor
                .submit(&settings, matrix_ingress(), fixture.driver.clone(), command),
        );
        let drain = async {
            hook.snapshot_ready.notified().await;
            let pending_task = fixture.task().await;
            assert_eq!(pending_task.status, transition_status);
            assert_eq!(
                pending_task.execution_epoch,
                fixture.scope.execution_epoch() + 1
            );
            assert_eq!(
                fixture.goal().await.pending_call_epoch,
                Some(fixture.scope.execution_epoch())
            );
            assert!(fixture.supervisor.owns_scope(&fixture.scope).await);
            drain_fixture_provider_failure(&fixture, &fixture.scope).await;
            assert!(!fixture.supervisor.owns_scope(&fixture.scope).await);
            assert_eq!(fixture.task().await.status, final_status);
            hook.release_snapshot.notify_one();
        };
        let (submission, ()) = timeout(Duration::from_secs(1), async {
            tokio::join!(submit, drain)
        })
        .await
        .expect("hold the projection recheck until the ordinary drain retires the worker");
        let mut submission = submission.unwrap();
        assert_eq!(
            submission.response(),
            &GoalResponse::TransitionPending(action)
        );
        fixture.driver.deny_bind.store(revoked, Ordering::SeqCst);
        if disabled {
            let mut config = fixture.live.snapshot();
            config.goal.enabled = false;
            fixture
                .live
                .publish(fixture.live.next_revision().unwrap(), config)
                .unwrap();
        }
        let response = fixture
            .supervisor
            .launch_after_response(&fixture.source, &mut submission)
            .await
            .unwrap();
        if revoked || disabled {
            assert!(response.is_none(), "revoked session received {response:?}");
            assert_eq!(fixture.task().await.status, final_status);
            assert!(fixture.goal().await.pending_call_id.is_none());
            return;
        }
        let projection = match (final_status, response) {
            (TaskStatus::Failed, Some(GoalResponse::Terminal(projection)))
            | (TaskStatus::Cancelled, Some(GoalResponse::Cancelled(projection))) => projection,
            (_, response) => {
                panic!("the receipt must report its exact final outcome: {response:?}")
            }
        };
        let task = fixture.task().await;
        assert_eq!(projection.task_id, fixture.scope.task_id());
        assert_eq!(projection.status, final_status);
        assert_eq!(projection.execution_epoch, task.execution_epoch);
        assert_eq!(projection.accounting_state, GoalAccountingState::Missing);
        let goal = fixture.goal().await;
        assert!(goal.pending_call_id.is_none());
        assert!(goal.pending_call_epoch.is_none());
        if final_status == TaskStatus::Failed {
            assert_eq!(
                fixture.reason().await.as_deref(),
                Some("accounting_missing_or_invalid")
            );
        }
    }

    #[tokio::test]
    async fn supervisor_pause_receipt_survives_ordinary_drain_during_submission_projection() {
        assert_lifecycle_receipt_survives_projection_race(
            GoalCommand::Pause { immediate: true },
            zeroclaw_goal::GoalPendingAction::Pause,
            TaskStatus::Paused,
            TaskStatus::Failed,
            false,
            false,
        )
        .await;
    }

    #[tokio::test]
    async fn supervisor_cancel_receipt_survives_ordinary_drain_during_submission_projection() {
        assert_lifecycle_receipt_survives_projection_race(
            GoalCommand::Cancel,
            zeroclaw_goal::GoalPendingAction::Cancel,
            TaskStatus::Cancelled,
            TaskStatus::Cancelled,
            false,
            false,
        )
        .await;
    }

    #[tokio::test]
    async fn supervisor_cancel_receipt_is_hidden_after_session_revocation() {
        assert_lifecycle_receipt_survives_projection_race(
            GoalCommand::Cancel,
            zeroclaw_goal::GoalPendingAction::Cancel,
            TaskStatus::Cancelled,
            TaskStatus::Cancelled,
            true,
            false,
        )
        .await;
    }

    #[tokio::test]
    async fn supervisor_disabled_mode_hides_final_lifecycle_receipts() {
        for (command, action, transition, final_status) in [
            (
                GoalCommand::Pause { immediate: true },
                zeroclaw_goal::GoalPendingAction::Pause,
                TaskStatus::Paused,
                TaskStatus::Failed,
            ),
            (
                GoalCommand::Cancel,
                zeroclaw_goal::GoalPendingAction::Cancel,
                TaskStatus::Cancelled,
                TaskStatus::Cancelled,
            ),
        ] {
            assert_lifecycle_receipt_survives_projection_race(
                command,
                action,
                transition,
                final_status,
                false,
                true,
            )
            .await;
        }
    }

    async fn drain_fixture_provider_failure(fixture: &Fixture, scope: &GoalExecutionScope) {
        fixture.driver.release.add_permits(1);
        let error = timeout(Duration::from_secs(1), fixture.supervisor.drain(scope))
            .await
            .expect("the released fixture worker must settle")
            .unwrap_err();
        assert!(format!("{error:#}").contains("fixture provider failed"));
    }

    async fn submit_fixture_resume(fixture: &Fixture) -> zeroclaw_goal::GoalExecutionSubmission {
        let submission = fixture
            .supervisor
            .submit(
                &host_settings(&fixture.config),
                matrix_ingress(),
                fixture.driver.clone(),
                GoalCommand::Resume { response: None },
            )
            .await
            .unwrap();
        assert!(matches!(submission.response(), GoalResponse::Resumed(_)));
        submission
    }

    async fn start_fixture_near_epoch_ceiling(accounting: Option<GoalAccountingState>) -> Fixture {
        let mut fixture =
            Fixture::new(HeldTurn::Parent, ScriptedFault::ParentError, accounting).await;
        let mut initial = fixture.started.take().unwrap();
        fixture
            .supervisor
            .pause_before_launch(&mut initial, GoalPauseReason::OperatorPaused)
            .await
            .unwrap();
        drop(initial);
        let paused = fixture.task().await;
        assert_eq!(paused.status, TaskStatus::Paused);
        // Skip only the early epochs, then use real transition predicates for
        // acquiring and fencing the worker and settling the saturated task.
        assert_eq!(
            rusqlite::Connection::open(&fixture.driver.inner.control_db)
                .unwrap()
                .execute(
                    "UPDATE tasks SET execution_epoch = ?1
                      WHERE id = ?2 AND session_id = ?3 AND kind = 'goal'
                        AND status = 'paused' AND execution_epoch = ?4",
                    rusqlite::params![
                        i64::MAX - 3,
                        fixture.scope.task_id(),
                        fixture.scope.session_id(),
                        paused.execution_epoch,
                    ],
                )
                .unwrap(),
            1
        );
        fixture.started = Some(submit_fixture_resume(&fixture).await);
        let running = fixture.task().await;
        assert_eq!(running.id, fixture.scope.task_id());
        assert_eq!(running.status, TaskStatus::Running);
        assert_eq!(running.execution_epoch, i64::MAX - 2);
        fixture.scope = GoalExecutionScope::new(
            running.id,
            fixture.scope.session_id(),
            running.execution_epoch,
        )
        .unwrap();
        fixture.start().await;
        fixture
    }

    #[tokio::test]
    async fn restart_registry_failures_still_wait_for_admitted_parent() {
        let mut fixture =
            Fixture::new_with_registry(HeldTurn::Parent, None, None, false, |store| {
                Arc::new(ProjectionRaceRegistry {
                    store,
                    resume: Arc::new(ResumeAtProjection::default()),
                    admission_cleanup: None,
                    worker_failure: None,
                })
            })
            .await;
        fixture.start().await;
        let entered = Arc::new(Notify::new());
        let restart =
            RESTART_READ_FAILURE.scope(entered.clone(), fixture.supervisor.pause_for_restart());
        tokio::pin!(restart);
        tokio::select! {
            result = &mut restart => panic!("restart returned before parent settlement: {result:?}"),
            () = entered.notified() => {}
        }
        assert!(
            timeout(Duration::from_millis(50), &mut restart)
                .await
                .is_err(),
            "restart must continue waiting for the admitted parent"
        );
        fixture.driver.release.add_permits(1);
        let result = timeout(Duration::from_secs(2), &mut restart)
            .await
            .expect("restart must finish after the parent settles");
        assert!(
            format!("{:#}", result.unwrap_err()).contains("fixture restart registry read failed")
        );
        assert!(fixture.goal().await.pending_call_id.is_none());
    }

    async fn saturated_launch() -> Fixture {
        let mut fixture =
            Fixture::new_with_registry(HeldTurn::Parent, None, None, false, |store| store).await;
        let mut initial = fixture.started.take().unwrap();
        fixture
            .supervisor
            .pause_before_launch(&mut initial, GoalPauseReason::OperatorPaused)
            .await
            .unwrap();
        drop(initial);
        let paused = fixture.task().await;
        assert_eq!(rusqlite::Connection::open(&fixture.driver.inner.control_db).unwrap().execute(
            "UPDATE tasks SET execution_epoch = ?1 WHERE id = ?2 AND session_id = ?3 AND status = 'paused' AND execution_epoch = ?4",
            rusqlite::params![i64::MAX - 1, fixture.scope.task_id(), fixture.scope.session_id(), paused.execution_epoch],
        ).unwrap(), 1);
        fixture.started = Some(submit_fixture_resume(&fixture).await);
        let running = fixture.task().await;
        assert_eq!(running.execution_epoch, i64::MAX);
        fixture.scope =
            GoalExecutionScope::new(running.id, fixture.scope.session_id(), i64::MAX).unwrap();
        fixture
    }

    #[tokio::test]
    async fn restart_fences_running_saturated_epoch_before_settling_parent() {
        let mut fixture = saturated_launch().await;
        fixture.start().await;
        let restart = fixture.supervisor.pause_for_restart();
        let observe = async {
            timeout(Duration::from_secs(2), async {
                while fixture.task().await.status == TaskStatus::Running {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("restart must fence before waiting for the parent");
            assert_eq!(fixture.task().await.status, TaskStatus::Failed);
            assert_eq!(
                fixture.reason().await.as_deref(),
                Some("goal_epoch_exhausted")
            );
            fixture.driver.release.add_permits(1);
        };
        let (result, ()) = timeout(Duration::from_secs(2), async {
            tokio::join!(restart, observe)
        })
        .await
        .unwrap();
        result.unwrap();
        assert!(fixture.goal().await.pending_call_id.is_none());
        assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    }

    #[tokio::test]
    async fn supervisor_pause_receipt_omits_resumed_failure_at_epoch_ceiling() {
        let fixture = start_fixture_near_epoch_ceiling(None).await;
        let mut pause = fixture.pause().await;
        let paused = fixture.task().await;
        assert_eq!(paused.status, TaskStatus::Paused);
        assert_eq!(paused.execution_epoch, i64::MAX - 1);
        drain_fixture_provider_failure(&fixture, &fixture.scope).await;
        assert!(!fixture.supervisor.owns_scope(&fixture.scope).await);

        // Model the competing commits between the receipt handoff's lease
        // release and its first read. Use the guarded store transitions so
        // this setup need not bypass the supervisor's command serialization.
        assert_eq!(
            fixture
                .store
                .resume_session_goal(
                    &paused.id,
                    fixture.scope.session_id(),
                    paused.execution_epoch,
                    paused.owner_pid,
                    &paused.owner_boot_id,
                )
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        let resumed = fixture.task().await;
        assert_eq!(resumed.id, paused.id);
        assert_eq!(resumed.status, TaskStatus::Running);
        assert_eq!(resumed.execution_epoch, i64::MAX);
        assert_eq!(
            fixture
                .store
                .finish_session_goal(
                    &resumed.id,
                    fixture.scope.session_id(),
                    resumed.execution_epoch,
                    TaskStatus::Failed,
                    Some("parent_operation_failed".into()),
                )
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        let failed = fixture.task().await;
        assert_eq!(failed.id, paused.id);
        assert_eq!(failed.status, TaskStatus::Failed);
        assert_eq!(failed.execution_epoch, i64::MAX);
        assert_eq!(fixture.goal().await.pause_reason, None);
        assert_eq!(
            fixture.reason().await.as_deref(),
            Some("parent_operation_failed")
        );
        let response = fixture
            .supervisor
            .launch_after_response(&fixture.source, &mut pause)
            .await
            .unwrap();
        assert!(
            response.is_none(),
            "the resumed epoch's failure cannot complete the old Pause: {response:?}"
        );
    }

    #[tokio::test]
    async fn supervisor_pause_receipt_reports_direct_paused_failure_at_epoch_ceiling() {
        let fixture = start_fixture_near_epoch_ceiling(Some(GoalAccountingState::Missing)).await;
        let mut pause = fixture.pause().await;
        let paused = fixture.task().await;
        assert_eq!(paused.status, TaskStatus::Paused);
        assert_eq!(paused.execution_epoch, i64::MAX - 1);
        drain_fixture_provider_failure(&fixture, &fixture.scope).await;
        assert!(!fixture.supervisor.owns_scope(&fixture.scope).await);
        assert_eq!(
            fixture.reason().await.as_deref(),
            Some("accounting_missing_or_invalid")
        );
        let response = fixture
            .supervisor
            .launch_after_response(&fixture.source, &mut pause)
            .await
            .unwrap();
        let Some(GoalResponse::Terminal(projection)) = response else {
            panic!("direct failure of the saturated Pause must still be reported: {response:?}");
        };
        assert_eq!(projection.task_id, paused.id);
        assert_eq!(projection.status, TaskStatus::Failed);
        assert_eq!(projection.execution_epoch, i64::MAX);
        assert_eq!(
            projection.pause_reason,
            Some(GoalPauseReason::OperatorPaused)
        );
        assert_eq!(projection.accounting_state, GoalAccountingState::Missing);
    }

    #[tokio::test]
    async fn supervisor_checked_spend_refusal_pauses_or_hands_combined_sql_failure_once() {
        for sql_failure in [false, true] {
            let mut fixture = Fixture::new(
                HeldTurn::Parent,
                ScriptedFault::ParentSpendRefusal(SpendRefusalCase::Clean),
                None,
            )
            .await;
            if sql_failure {
                let connection = rusqlite::Connection::open(
                    fixture._directory.path().join("control/control_plane.db"),
                )
                .unwrap();
                connection.execute_batch("CREATE TRIGGER fail_spend_pause BEFORE UPDATE OF status ON tasks WHEN NEW.status = 'paused' BEGIN SELECT RAISE(FAIL, 'fixture supervised spend pause SQL failure'); END;").unwrap();
            }
            fixture.start().await;
            fixture.driver.release.add_permits(1);
            let result = fixture.supervisor.drain(&fixture.scope).await;
            if sql_failure {
                let text = result.unwrap_err().to_string();
                assert!(
                    text.contains("fixture supervised spend pause SQL failure"),
                    "{text}"
                );
                assert!(
                    text.contains("fixture ordinary daily spend refused"),
                    "{text}"
                );
                assert_eq!(fixture.task().await.status, TaskStatus::Failed);
                assert_eq!(
                    fixture.reason().await.as_deref(),
                    Some("lifecycle_persistence_failed")
                );
            } else {
                assert_eq!(result.unwrap(), GoalExecutionOutcome::BudgetPaused);
                assert_eq!(fixture.task().await.status, TaskStatus::Paused);
                assert_eq!(
                    fixture.goal().await.pause_reason,
                    Some(GoalPauseReason::BudgetExhausted)
                );
            }
            let script = fixture.driver.inner.script.lock().unwrap();
            assert_eq!(script.published_core_errors.len(), usize::from(sql_failure));
            assert_eq!(
                script
                    .published_notices
                    .iter()
                    .filter(|notice| matches!(
                        notice,
                        zeroclaw_goal::GoalExecutionNotice::Failed(_)
                    ))
                    .count(),
                usize::from(sql_failure)
            );
            if sql_failure {
                assert_eq!(
                    script.published_core_errors[0]
                        .matches("fixture ordinary daily spend refused")
                        .count(),
                    1
                );
                assert!(
                    script.published_core_errors[0]
                        .contains("fixture supervised spend pause SQL failure")
                );
            }
        }
    }

    #[tokio::test]
    async fn supervisor_failed_refusal_checkpoint_publishes_only_new_diagnostic() {
        const NATIVE: &str = "fixture ordinary spend limit reached";
        const CHECKPOINT: &str = "fixture cannot checkpoint unpaired or failed history";
        const TRANSITION: &str = "fixture terminal transition write failure";
        for transition_failure in [false, true] {
            let mut fixture = Fixture::new(
                HeldTurn::Parent,
                ScriptedFault::ParentCheckpointFailsAfterNativeNotice,
                None,
            )
            .await;
            if transition_failure {
                let connection = rusqlite::Connection::open(
                    fixture._directory.path().join("control/control_plane.db"),
                )
                .unwrap();
                connection
                    .execute_batch(
                        "CREATE TRIGGER fail_terminal_checkpoint BEFORE UPDATE OF status ON tasks
                         WHEN NEW.status = 'failed' AND NEW.error = 'parent_checkpoint_failed'
                         BEGIN SELECT RAISE(FAIL, 'fixture terminal transition write failure'); END;",
                    )
                    .unwrap();
            }

            fixture.start().await;
            fixture.driver.release.add_permits(1);
            let error = fixture.supervisor.drain(&fixture.scope).await.unwrap_err();
            let combined = format!("{error:#}");
            assert_eq!(combined.matches(NATIVE).count(), 1, "{combined}");
            assert_eq!(combined.matches(CHECKPOINT).count(), 1, "{combined}");
            assert_eq!(
                combined.matches(TRANSITION).count(),
                usize::from(transition_failure),
                "{combined}"
            );

            let task = fixture.task().await;
            let reason = fixture.reason().await;
            let script = fixture.driver.inner.script.lock().unwrap();
            assert_eq!(script.published_core_errors.len(), 2);
            assert!(script.published_core_errors[0].contains(NATIVE));
            assert!(!script.published_core_errors[0].contains(CHECKPOINT));
            assert!(script.published_core_errors[1].contains(CHECKPOINT));
            assert!(!script.published_core_errors[1].contains(NATIVE));
            assert_eq!(
                script.published_core_errors[1].matches(TRANSITION).count(),
                usize::from(transition_failure)
            );
            let terminal_notices = script
                .published_notices
                .iter()
                .filter(|notice| matches!(notice, zeroclaw_goal::GoalExecutionNotice::Failed(_)))
                .count();
            assert_eq!(task.status, TaskStatus::Failed);
            assert_eq!(
                reason.as_deref(),
                Some(if transition_failure {
                    "executor_failed"
                } else {
                    "parent_checkpoint_failed"
                })
            );
            assert_eq!(terminal_notices, 1);
        }
    }

    #[tokio::test]
    async fn supervisor_cancel_drain_retires_predecessor_replaced_during_classification() {
        let mut fixture = Fixture::new_with_registry(
            HeldTurn::Parent,
            None,
            Some(GoalAccountingState::Complete),
            false,
            |store| {
                Arc::new(ProjectionRaceRegistry {
                    store,
                    resume: Arc::new(ResumeAtProjection::default()),
                    admission_cleanup: None,
                    worker_failure: None,
                })
            },
        )
        .await;
        fixture.start().await;
        let mut cancel = fixture
            .supervisor
            .submit(
                &host_settings(&fixture.config),
                matrix_ingress(),
                fixture.driver.clone(),
                GoalCommand::Cancel,
            )
            .await
            .unwrap();
        assert!(matches!(
            cancel.response(),
            GoalResponse::TransitionPending(zeroclaw_goal::GoalPendingAction::Cancel)
        ));
        let hook = Arc::new(ReplaceDuringCancelDrain {
            supervisor: Arc::downgrade(&fixture.supervisor),
            scope: fixture.scope.clone(),
            config: fixture.config.clone(),
            driver: fixture.driver.clone(),
            released: AtomicBool::new(false),
            replacement: Mutex::new(None),
        });
        let response = CANCEL_DRAIN_REPLACEMENT
            .scope(
                hook.clone(),
                fixture
                    .supervisor
                    .launch_after_response(&fixture.source, &mut cancel),
            )
            .await;
        let replacement = hook.replacement.lock().unwrap().take().unwrap();
        let current = fixture.task().await;
        assert_ne!(current.id, fixture.scope.task_id());
        assert_eq!(current.id, replacement);
        assert_eq!(current.status, TaskStatus::Running);
        assert_eq!(current.execution_epoch, 1);
        assert!(
            fixture
                .store
                .get_goal_task(fixture.scope.task_id())
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            matches!(response, Ok(None)),
            "a replaced predecessor has no cancellation notice: {response:?}"
        );
        assert!(!fixture.supervisor.owns_scope(&fixture.scope).await);
    }

    #[tokio::test]
    async fn supervisor_settled_parent_and_verifier_errors_preserve_operator_pause_and_original_error()
     {
        for (turn, fault, cause) in [
            (
                HeldTurn::Parent,
                ScriptedFault::ParentError,
                "fixture provider failed",
            ),
            (
                HeldTurn::Verifier,
                ScriptedFault::VerifierError,
                "fixture verifier failed",
            ),
        ] {
            let mut fixture = Fixture::new(turn, fault, None).await;
            fixture.start().await;
            let mut pause = fixture.pause().await;
            fixture.driver.release.add_permits(1);
            let error = fixture.supervisor.drain(&fixture.scope).await.unwrap_err();
            assert!(format!("{error:#}").contains(cause));
            assert!(matches!(
                fixture
                    .supervisor
                    .launch_after_response(&fixture.source, &mut pause)
                    .await
                    .unwrap(),
                Some(GoalResponse::Paused(_))
            ));
            let task = fixture.task().await;
            assert_eq!(task.status, TaskStatus::Paused);
            assert_eq!(task.execution_epoch, fixture.scope.execution_epoch() + 1);
            let goal = fixture.goal().await;
            assert_eq!(goal.pause_reason, Some(GoalPauseReason::OperatorPaused));
            assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
            assert!(goal.pending_call_id.is_none());
            assert!(goal.pending_call_epoch.is_none());
            assert_eq!(fixture.reason().await, None);
            assert!(!fixture.supervisor.owns_scope(&fixture.scope).await);
            let history = fixture
                .driver
                .inner
                .sessions
                .try_load(fixture.scope.session_id())
                .unwrap();
            assert_eq!(
                history.len(),
                usize::from(matches!(turn, HeldTurn::Verifier))
            );
            if matches!(turn, HeldTurn::Verifier) {
                assert_eq!(history[0].content, "candidate");
            }
            let steps = &fixture.driver.inner.script.lock().unwrap().steps;
            assert_eq!(
                steps
                    .iter()
                    .filter(|step| matches!(step, ScriptedStep::Parent(_)))
                    .count(),
                1
            );
            assert_eq!(
                steps
                    .iter()
                    .filter(|step| matches!(step, ScriptedStep::Verifier(_)))
                    .count(),
                usize::from(matches!(turn, HeldTurn::Verifier))
            );
        }
    }

    #[tokio::test]
    async fn supervisor_settled_parent_and_verifier_errors_preserve_restart_pause() {
        for (turn, fault) in [
            (HeldTurn::Parent, ScriptedFault::ParentError),
            (HeldTurn::Verifier, ScriptedFault::VerifierError),
        ] {
            let mut fixture = Fixture::new(turn, fault, None).await;
            fixture.start().await;
            let supervisor = fixture.supervisor.clone();
            let restart =
                zeroclaw_spawn::spawn!(async move { supervisor.pause_for_restart().await });
            timeout(Duration::from_secs(1), async {
                loop {
                    if fixture.task().await.status == TaskStatus::Paused {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            fixture.driver.release.add_permits(1);
            timeout(Duration::from_secs(1), restart)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let task = fixture.task().await;
            assert_eq!(task.status, TaskStatus::Paused);
            let goal = fixture.goal().await;
            assert_eq!(goal.pause_reason, Some(GoalPauseReason::DaemonRestart));
            assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
            assert_eq!(fixture.reason().await, None);
            assert!(!fixture.supervisor.owns_scope(&fixture.scope).await);
        }
    }

    #[tokio::test]
    async fn supervisor_incomplete_accounting_still_fails_after_operator_pause() {
        for state in [
            GoalAccountingState::Missing,
            GoalAccountingState::Invalid,
            GoalAccountingState::OutcomeUnknown,
        ] {
            let mut fixture =
                Fixture::new(HeldTurn::Parent, ScriptedFault::ParentError, Some(state)).await;
            fixture.start().await;
            let mut pause = fixture.pause().await;
            fixture.driver.release.add_permits(1);
            let error = fixture.supervisor.drain(&fixture.scope).await.unwrap_err();
            assert!(format!("{error:#}").contains("fixture provider failed"));
            let task = fixture.task().await;
            assert_eq!(task.status, TaskStatus::Failed);
            assert_eq!(task.execution_epoch, fixture.scope.execution_epoch() + 2);
            let goal = fixture.goal().await;
            assert_eq!(goal.accounting_state, state);
            assert!(goal.pending_call_id.is_none());
            assert!(goal.pending_call_epoch.is_none());
            assert_eq!(
                fixture.reason().await.as_deref(),
                Some(match state {
                    GoalAccountingState::OutcomeUnknown => "accounting_outcome_unknown",
                    _ => "accounting_missing_or_invalid",
                })
            );
            assert!(!fixture.supervisor.owns_scope(&fixture.scope).await);
            let response = fixture
                .supervisor
                .launch_after_response(&fixture.source, &mut pause)
                .await
                .unwrap();
            let Some(GoalResponse::Terminal(projection)) = response else {
                panic!("unsafe accounting must complete Pause as terminal: {response:?}");
            };
            assert_eq!(projection.task_id, task.id);
            assert_eq!(projection.status, TaskStatus::Failed);
            assert_eq!(projection.execution_epoch, task.execution_epoch);
            assert_eq!(projection.accounting_state, state);
            drop(pause);

            let mut replacement = fixture.start_replacement().await;
            assert!(matches!(replacement.response(), GoalResponse::Started(_)));
            assert_ne!(fixture.task().await.id, task.id);
            fixture
                .supervisor
                .pause_before_launch(&mut replacement, GoalPauseReason::OperatorPaused)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn supervisor_clean_goal_budget_pause_retires_worker_and_resumes_after_raise() {
        let mut fixture = Fixture::new_with_real_accounting(
            HeldTurn::AfterParent,
            ScriptedFault::ParentOwnBudgetAfterTools,
            None,
            true,
        )
        .await;
        fixture.start().await;
        fixture.driver.release.add_permits(1);
        let outcome = fixture.supervisor.drain(&fixture.scope).await.unwrap();
        assert_eq!(outcome, zeroclaw_goal::GoalExecutionOutcome::BudgetPaused);

        let task = fixture.task().await;
        assert_eq!(task.status, TaskStatus::Paused);
        assert_eq!(task.execution_epoch, fixture.scope.execution_epoch() + 1);
        let goal = fixture.goal().await;
        assert_eq!(goal.pause_reason, Some(GoalPauseReason::BudgetExhausted));
        assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
        assert!(goal.pending_call_id.is_none());
        assert!(goal.pending_call_epoch.is_none());
        assert!(!fixture.supervisor.owns_scope(&fixture.scope).await);

        let update = fixture
            .supervisor
            .submit(
                &host_settings(&fixture.config),
                matrix_ingress(),
                fixture.driver.clone(),
                GoalCommand::SetBudget(zeroclaw_commands::goal::GoalBudgetSelection::Limits(
                    zeroclaw_commands::goal::GoalBudgetLimits {
                        token_limit: Some(100),
                        cost_limit_usd: None,
                    },
                )),
            )
            .await
            .unwrap();
        assert!(matches!(update.response(), GoalResponse::BudgetUpdated(_)));
        drop(update);
        fixture.driver.inner.script.lock().unwrap().fault =
            Some(ScriptedFault::ParentOwnBudgetBeforeWork);
        let mut resume = submit_fixture_resume(&fixture).await;
        let resumed = fixture.task().await;
        assert_eq!(resumed.id, task.id);
        assert_eq!(resumed.status, TaskStatus::Running);
        let resumed_scope = GoalExecutionScope::new(
            resumed.id,
            resumed.session_id.unwrap(),
            resumed.execution_epoch,
        )
        .unwrap();
        fixture
            .supervisor
            .launch_after_response(&fixture.source, &mut resume)
            .await
            .unwrap();
        fixture.driver.release.add_permits(1);
        let outcome = fixture.supervisor.drain(&resumed_scope).await.unwrap();
        assert_eq!(outcome, zeroclaw_goal::GoalExecutionOutcome::Completed);
        assert_eq!(fixture.task().await.status, TaskStatus::Completed);
        assert!(!fixture.supervisor.owns_scope(&resumed_scope).await);

        let ledger = std::fs::read_to_string(&fixture.driver.inner.ledger_file).unwrap();
        let mut records = ledger.lines();
        let record: zeroclaw_config::cost::types::CostRecord =
            serde_json::from_str(records.next().unwrap()).unwrap();
        assert_eq!(record.usage.total_tokens, 12);
        assert_eq!(record.task_id.as_deref(), Some(fixture.scope.task_id()));
        assert!(records.next().is_none());
    }

    #[tokio::test]
    async fn supervisor_strict_ledger_failure_after_pause_is_terminal_even_when_goal_record_is_complete()
     {
        let mut fixture = Fixture::new_with_real_accounting(
            HeldTurn::AfterParent,
            ScriptedFault::CorruptLedgerAfterParent,
            None,
            true,
        )
        .await;
        fixture.enable_cost_limit().await;
        fixture.start().await;
        let goal = fixture.goal().await;
        assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
        assert!(goal.pending_call_id.is_none());
        assert!(goal.pending_call_epoch.is_none());
        drop(fixture.pause().await);
        fixture.driver.release.add_permits(1);

        let error = fixture.supervisor.drain(&fixture.scope).await.unwrap_err();
        assert!(format!("{error:#}").contains("failed to read Goal accounting"));
        assert_eq!(fixture.task().await.status, TaskStatus::Failed);
        assert_eq!(
            fixture.reason().await.as_deref(),
            Some("accounting_missing_or_invalid")
        );
        let ledger = std::fs::read_to_string(&fixture.driver.inner.ledger_file).unwrap();
        let mut lines = ledger.lines();
        let record: zeroclaw_config::cost::types::CostRecord =
            serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(record.usage.total_tokens, 12);
        assert_eq!(record.task_id.as_deref(), Some(fixture.scope.task_id()));
        assert_eq!(lines.next(), Some("{\"partial\":"));
        assert_eq!(lines.next(), None);
        assert!(!fixture.supervisor.owns_scope(&fixture.scope).await);
    }

    #[tokio::test]
    async fn supervisor_strict_ledger_failure_does_not_replace_cancel_or_damage_replacement() {
        for replace_before_drain in [false, true] {
            let mut fixture = Fixture::new_with_real_accounting(
                HeldTurn::AfterParent,
                ScriptedFault::CorruptLedgerAfterParent,
                None,
                true,
            )
            .await;
            fixture.enable_cost_limit().await;
            fixture.start().await;
            let cancel = fixture
                .supervisor
                .submit(
                    &host_settings(&fixture.config),
                    matrix_ingress(),
                    fixture.driver.clone(),
                    GoalCommand::Cancel,
                )
                .await
                .unwrap();
            assert!(matches!(
                cancel.response(),
                GoalResponse::TransitionPending(zeroclaw_goal::GoalPendingAction::Cancel)
            ));
            drop(cancel);
            assert_eq!(fixture.task().await.status, TaskStatus::Cancelled);

            let replacement = if replace_before_drain {
                Some(fixture.start_replacement().await)
            } else {
                None
            };
            fixture.driver.release.add_permits(1);
            let error = fixture.supervisor.drain(&fixture.scope).await.unwrap_err();
            let error = format!("{error:#}");
            if replace_before_drain {
                assert!(
                    error.contains("Goal extension disappeared while settling accounting"),
                    "unexpected old-worker error: {error}"
                );
            } else {
                assert!(
                    error.contains("failed to read Goal accounting"),
                    "unexpected old-worker error: {error}"
                );
                assert_eq!(fixture.task().await.status, TaskStatus::Cancelled);
            }
            let mut replacement = match replacement {
                Some(replacement) => replacement,
                None => fixture.start_replacement().await,
            };
            assert!(matches!(replacement.response(), GoalResponse::Started(_)));
            let current = fixture.task().await;
            assert_ne!(current.id, fixture.scope.task_id());
            assert_eq!(current.status, TaskStatus::Running);
            fixture
                .supervisor
                .pause_before_launch(&mut replacement, GoalPauseReason::OperatorPaused)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn resume_waits_for_predecessor_and_preserves_terminal_accounting_failure() {
        let mut fixture = Fixture::new_with_real_accounting(
            HeldTurn::AfterParent,
            ScriptedFault::CorruptLedgerAfterParent,
            None,
            true,
        )
        .await;
        fixture.enable_cost_limit().await;
        fixture.start().await;
        drop(fixture.pause().await);
        let zeroclaw_goal::GoalControlAdmission::Queued { response, deferred } = fixture
            .supervisor
            .admit_control(
                &host_settings(&fixture.config),
                matrix_ingress(),
                fixture.driver.clone(),
                GoalCommand::Resume { response: None },
            )
            .await
            .unwrap()
        else {
            panic!("resume must queue while the paused predecessor is owned");
        };
        assert!(matches!(response, GoalResponse::Queued(_)));
        let direct = fixture
            .supervisor
            .submit(
                &host_settings(&fixture.config),
                matrix_ingress(),
                fixture.driver.clone(),
                GoalCommand::Resume { response: None },
            )
            .await
            .unwrap();
        assert!(matches!(direct.response(), GoalResponse::Stale));
        drop(direct);
        let wait = deferred.wait();
        tokio::pin!(wait);
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(wait.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert_eq!(fixture.task().await.status, TaskStatus::Paused);
        fixture.driver.release.add_permits(1);
        let ready = timeout(Duration::from_secs(1), wait)
            .await
            .unwrap()
            .unwrap();
        let commit = ready.commit(&host_settings(&fixture.config)).await.unwrap();
        assert!(matches!(commit.response(), GoalResponse::Terminal(_)));
        drop(commit.release());
        assert_eq!(fixture.task().await.status, TaskStatus::Failed);
        assert_eq!(
            fixture.reason().await.as_deref(),
            Some("accounting_missing_or_invalid")
        );
        assert!(!fixture.supervisor.owns_scope(&fixture.scope).await);
    }

    #[tokio::test]
    async fn resume_waits_for_settled_predecessor_then_can_launch() {
        let mut fixture = Fixture::new(HeldTurn::Parent, ScriptedFault::ParentError, None).await;
        fixture.start().await;
        drop(fixture.pause().await);
        let zeroclaw_goal::GoalControlAdmission::Queued { response, deferred } = fixture
            .supervisor
            .admit_control(
                &host_settings(&fixture.config),
                matrix_ingress(),
                fixture.driver.clone(),
                GoalCommand::Resume { response: None },
            )
            .await
            .unwrap()
        else {
            panic!("resume must queue while the paused predecessor is owned");
        };
        assert!(matches!(response, GoalResponse::Queued(_)));
        let wait = deferred.wait();
        tokio::pin!(wait);
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(wait.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert_eq!(fixture.task().await.status, TaskStatus::Paused);
        fixture.driver.release.add_permits(1);
        let ready = timeout(Duration::from_secs(1), wait)
            .await
            .unwrap()
            .unwrap();
        let commit = ready.commit(&host_settings(&fixture.config)).await.unwrap();
        assert!(matches!(commit.response(), GoalResponse::Resumed(_)));
        let resumed_task = fixture.task().await;
        assert_eq!(resumed_task.status, TaskStatus::Running);
        assert_eq!(
            fixture.driver.inner.script.lock().unwrap().steps.len(),
            1,
            "the successor must not run before its resume notice"
        );
        let mut submission = commit.release();
        fixture
            .supervisor
            .launch_after_response(&fixture.source, &mut submission)
            .await
            .unwrap();
        timeout(Duration::from_secs(1), fixture.driver.entered.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        fixture.driver.release.add_permits(1);
        let resumed_scope = GoalExecutionScope::new(
            resumed_task.id,
            resumed_task.session_id.unwrap(),
            resumed_task.execution_epoch,
        )
        .unwrap();
        let error = fixture.supervisor.drain(&resumed_scope).await.unwrap_err();
        assert!(format!("{error:#}").contains("fixture provider failed"));
    }

    async fn queue_resume(fixture: &Fixture) -> zeroclaw_goal::GoalDeferredControl {
        let zeroclaw_goal::GoalControlAdmission::Queued { response, deferred } = fixture
            .supervisor
            .admit_control(
                &host_settings(&fixture.config),
                matrix_ingress(),
                fixture.driver.clone(),
                GoalCommand::Resume { response: None },
            )
            .await
            .unwrap()
        else {
            panic!("Resume must queue against the paused predecessor");
        };
        assert!(matches!(response, GoalResponse::Queued(_)));
        deferred
    }

    #[tokio::test]
    async fn supervisor_deferred_resume_projection_error_keeps_durable_applied_audit() {
        let mut fixture = Fixture::new(HeldTurn::Parent, ScriptedFault::ParentError, None).await;
        fixture.start().await;
        drop(fixture.pause().await);
        let deferred = queue_resume(&fixture).await;
        fixture.driver.release.add_permits(1);
        let ready = timeout(Duration::from_secs(1), deferred.wait())
            .await
            .unwrap()
            .unwrap();
        let db =
            rusqlite::Connection::open(fixture._directory.path().join("control/control_plane.db"))
                .unwrap();
        super::inject_projection_failure(&db, true, false);
        drop(db);
        let error = ready
            .commit(&host_settings(&fixture.config))
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("get goal task"), "{error:#}");
        let task = fixture.task().await;
        assert_eq!(task.id, fixture.scope.task_id());
        assert_eq!(task.status, TaskStatus::Failed);
        assert_eq!(task.execution_epoch, fixture.scope.execution_epoch() + 3);
        assert_eq!(fixture.driver.entered.available_permits(), 0);
        assert_eq!(fixture.intent_states(), vec![("applied".to_owned(), None)]);
    }

    #[tokio::test]
    async fn supervisor_duplicate_deferred_resume_is_superseded_after_successor_launch() {
        let mut fixture = Fixture::new(HeldTurn::Parent, ScriptedFault::ParentError, None).await;
        fixture.start().await;
        drop(fixture.pause().await);

        let first = queue_resume(&fixture).await;
        let second = queue_resume(&fixture).await;
        assert_eq!(
            fixture.intent_states(),
            vec![("pending".to_owned(), None); 2]
        );
        fixture.driver.release.add_permits(1);

        let ready = timeout(Duration::from_secs(1), first.wait())
            .await
            .unwrap()
            .unwrap();
        let first = ready.commit(&host_settings(&fixture.config)).await.unwrap();
        assert!(matches!(first.response(), GoalResponse::Resumed(_)));
        fixture
            .supervisor
            .launch_after_response(&fixture.source, &mut first.release())
            .await
            .unwrap();
        timeout(Duration::from_secs(1), fixture.driver.entered.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        let winner = fixture.task().await;
        assert_eq!(winner.id, fixture.scope.task_id());
        assert_eq!(winner.status, TaskStatus::Running);
        assert_eq!(winner.execution_epoch, fixture.scope.execution_epoch() + 2);
        let winner_scope = GoalExecutionScope::new(
            winner.id,
            winner.session_id.unwrap(),
            winner.execution_epoch,
        )
        .unwrap();
        assert!(fixture.supervisor.owns_scope(&winner_scope).await);

        // The second intent is valid work that lost its binding, not a closed
        // session. It must reach ordinary commit/audit without draining A's
        // successor or admitting another execution.
        let ready = timeout(Duration::from_secs(1), second.wait())
            .await
            .unwrap()
            .expect("a newer worker supersedes the old Resume, not its live session");
        let second = ready.commit(&host_settings(&fixture.config)).await.unwrap();
        assert!(matches!(second.response(), GoalResponse::AlreadyActive));
        assert!(
            fixture
                .supervisor
                .launch_after_response(&fixture.source, &mut second.release())
                .await
                .unwrap()
                .is_none()
        );
        let current = fixture.task().await;
        assert_eq!(current.id, winner_scope.task_id());
        assert_eq!(current.status, TaskStatus::Running);
        assert_eq!(current.execution_epoch, winner_scope.execution_epoch());
        assert!(fixture.supervisor.owns_scope(&winner_scope).await);
        let mut audits = fixture.intent_states();
        audits.sort();
        assert_eq!(
            audits,
            vec![
                ("applied".to_owned(), None),
                ("superseded".to_owned(), Some("binding_changed".to_owned())),
            ]
        );

        fixture.driver.release.add_permits(1);
        let error = fixture.supervisor.drain(&winner_scope).await.unwrap_err();
        assert!(format!("{error:#}").contains("fixture provider failed"));
        assert!(!fixture.supervisor.owns_scope(&winner_scope).await);
    }

    #[tokio::test]
    async fn restart_closes_resume_wait_without_losing_predecessor_custody() {
        let mut fixture = Fixture::new(HeldTurn::Parent, ScriptedFault::ParentError, None).await;
        fixture.start().await;
        drop(fixture.pause().await);
        let zeroclaw_goal::GoalControlAdmission::Queued { deferred, .. } = fixture
            .supervisor
            .admit_control(
                &host_settings(&fixture.config),
                matrix_ingress(),
                fixture.driver.clone(),
                GoalCommand::Resume { response: None },
            )
            .await
            .unwrap()
        else {
            panic!("resume must queue while the paused predecessor is owned");
        };
        let wait = deferred.wait();
        tokio::pin!(wait);
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(wait.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        let supervisor = fixture.supervisor.clone();
        let restart = zeroclaw_spawn::spawn!(async move { supervisor.pause_for_restart().await });
        let closed = timeout(Duration::from_secs(1), wait)
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            std::error::Error::source(&closed)
                .unwrap()
                .is::<zeroclaw_goal::GoalCheckpointClosed>()
        );
        assert!(fixture.supervisor.owns_scope(&fixture.scope).await);
        fixture.driver.release.add_permits(1);
        timeout(Duration::from_secs(1), restart)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(fixture.task().await.status, TaskStatus::Paused);
        assert!(!fixture.supervisor.owns_scope(&fixture.scope).await);
        assert_eq!(
            fixture.intent_states(),
            vec![("abandoned".to_owned(), Some("session_closed".to_owned()))]
        );
    }

    #[tokio::test]
    async fn supervisor_unpaused_parent_error_remains_terminal() {
        let mut fixture = Fixture::new(HeldTurn::Parent, ScriptedFault::ParentError, None).await;
        fixture.start().await;
        fixture.driver.release.add_permits(1);
        let error = fixture.supervisor.drain(&fixture.scope).await.unwrap_err();
        assert!(format!("{error:#}").contains("fixture provider failed"));
        assert_eq!(fixture.task().await.status, TaskStatus::Failed);
        assert_eq!(
            fixture.reason().await.as_deref(),
            Some("parent_operation_failed")
        );
    }

    #[tokio::test]
    async fn supervisor_cancel_observes_worker_registered_while_waiting_for_command_lease() {
        let mut fixture = Fixture::new(HeldTurn::Parent, ScriptedFault::ParentError, None).await;
        fixture.driver.hold_rebind.store(true, Ordering::SeqCst);
        let supervisor = fixture.supervisor.clone();
        let source = fixture.source.clone();
        let mut started = fixture.started.take().unwrap();
        let launch = zeroclaw_spawn::spawn!(async move {
            supervisor
                .launch_after_response(&source, &mut started)
                .await
        });
        timeout(
            Duration::from_secs(1),
            fixture.driver.rebind_entered.acquire(),
        )
        .await
        .unwrap()
        .unwrap()
        .forget();
        let supervisor = fixture.supervisor.clone();
        let config = fixture.config.clone();
        let driver = fixture.driver.clone();
        let cancel = zeroclaw_spawn::spawn!(async move {
            supervisor
                .submit(
                    &host_settings(&config),
                    matrix_ingress(),
                    driver,
                    GoalCommand::Cancel,
                )
                .await
        });
        timeout(Duration::from_secs(1), async {
            while fixture.driver.binds.load(Ordering::SeqCst) < 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        fixture.driver.release_rebind.add_permits(1);
        launch.await.unwrap().unwrap();
        let mut cancel = timeout(Duration::from_secs(1), cancel)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(
            cancel.response(),
            GoalResponse::TransitionPending(zeroclaw_goal::GoalPendingAction::Cancel)
        ));
        fixture.driver.release.add_permits(1);
        assert!(matches!(
            fixture
                .supervisor
                .launch_after_response(&fixture.source, &mut cancel)
                .await
                .unwrap(),
            Some(GoalResponse::Cancelled(_))
        ));
        assert_eq!(fixture.task().await.status, TaskStatus::Cancelled);
        assert!(!fixture.supervisor.owns_scope(&fixture.scope).await);
    }

    #[tokio::test]
    async fn supervisor_worker_panic_closes_queued_checkpoint_and_normal_drain_fails_missing_completion()
     {
        for accounting in [None, Some(GoalAccountingState::OutcomeUnknown)] {
            let mut fixture =
                Fixture::new(HeldTurn::Parent, ScriptedFault::ParentPanic, accounting).await;
            fixture.start().await;
            let zeroclaw_goal::GoalControlAdmission::Queued { deferred, .. } = fixture
                .supervisor
                .admit_control(
                    &host_settings(&fixture.config),
                    matrix_ingress(),
                    fixture.driver.clone(),
                    GoalCommand::Pause { immediate: false },
                )
                .await
                .unwrap()
            else {
                panic!("active parent must queue the control");
            };
            assert_eq!(fixture.intent_states(), vec![("pending".to_owned(), None)]);
            fixture.driver.release.add_permits(1);
            let closed = match timeout(Duration::from_secs(1), deferred.wait())
                .await
                .unwrap()
            {
                Err(closed) => closed,
                Ok(_) => panic!("a panicked worker must not admit the queued control"),
            };
            assert!(
                std::error::Error::source(&closed)
                    .unwrap()
                    .is::<zeroclaw_goal::GoalCheckpointClosed>()
            );
            let settled_intents = vec![(
                "superseded".to_owned(),
                Some("checkpoint_closed".to_owned()),
            )];
            assert_eq!(fixture.intent_states(), settled_intents);
            let error = fixture.supervisor.drain(&fixture.scope).await.unwrap_err();
            assert!(format!("{error:#}").contains("stopped without reporting its completion"));
            assert_eq!(fixture.task().await.status, TaskStatus::Failed);
            let goal = fixture.goal().await;
            assert_eq!(
                goal.accounting_state,
                accounting.unwrap_or(GoalAccountingState::Complete)
            );
            assert!(goal.pending_call_id.is_none());
            assert!(goal.pending_call_epoch.is_none());
            assert_eq!(
                fixture.reason().await.as_deref(),
                Some(if accounting.is_some() {
                    "accounting_outcome_unknown"
                } else {
                    "executor_failed"
                })
            );
            assert_eq!(fixture.intent_states(), settled_intents);
            assert!(!fixture.supervisor.owns_scope(&fixture.scope).await);
        }
    }

    #[tokio::test]
    async fn supervisor_missing_completion_is_terminal_even_after_operator_pause() {
        let mut fixture = Fixture::new(HeldTurn::Parent, ScriptedFault::ParentPanic, None).await;
        fixture.start().await;
        let mut pause = fixture.pause().await;
        fixture.driver.release.add_permits(1);
        let error = fixture.supervisor.drain(&fixture.scope).await.unwrap_err();
        assert!(format!("{error:#}").contains("stopped without reporting its completion"));
        let failed = fixture.task().await;
        assert_eq!(failed.status, TaskStatus::Failed);
        assert_eq!(fixture.reason().await.as_deref(), Some("executor_failed"));
        assert!(!fixture.supervisor.owns_scope(&fixture.scope).await);

        let follow_up = fixture
            .supervisor
            .launch_after_response(&fixture.source, &mut pause)
            .await
            .unwrap();
        let Some(GoalResponse::Terminal(projection)) = follow_up else {
            panic!("the pending Pause must report its exact failure after drain: {follow_up:?}");
        };
        assert_eq!(projection.task_id, fixture.scope.task_id());
        assert_eq!(projection.status, TaskStatus::Failed);
        assert_eq!(projection.execution_epoch, failed.execution_epoch);
        assert_eq!(
            projection.execution_epoch,
            fixture.scope.execution_epoch() + 2
        );
    }

    impl Fixture {
        async fn await_cleanup(&self) {
            timeout(Duration::from_secs(3), async {
                while !self.supervisor.try_retire().await {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("launch cleanup must release custody");
        }

        async fn reject_launch(&mut self, revoke: bool) -> String {
            self.driver.deny_bind.store(revoke, Ordering::SeqCst);
            let error = self
                .supervisor
                .launch_after_response(&self.source, &mut self.started.take().unwrap())
                .await
                .unwrap_err();
            let message = format!("{error:#}");
            if revoke {
                assert!(message.contains("fixture session revoked"), "{message}");
            }
            message
        }

        fn raw_launch_state(&self, id: &str) -> (String, Option<String>, i64) {
            raw_task_state(&self.driver.inner.control_db, id)
        }

        async fn restore_unreadable_winner(
            &self,
            id: &str,
            before: &(String, Option<String>, i64),
        ) {
            let error = self.supervisor.drain(&self.scope).await.unwrap_err();
            assert!(format!("{error:#}").contains("depth"), "{error:#}");
            assert!(!self.supervisor.try_retire().await);
            assert_eq!(&self.raw_launch_state(id), before);
            let conn = rusqlite::Connection::open(&self.driver.inner.control_db).unwrap();
            assert_eq!(
                conn.execute(
                    "UPDATE tasks SET depth = 0 WHERE id = ?1 AND depth = 'corrupt'",
                    rusqlite::params![id],
                )
                .unwrap(),
                1
            );
        }

        async fn pause_epoch(&self) {
            self.pause_scope(&self.scope).await;
        }

        async fn pause_scope(&self, scope: &GoalExecutionScope) {
            assert_eq!(
                self.store
                    .pause_session_goal(
                        scope.task_id(),
                        scope.session_id(),
                        scope.execution_epoch(),
                        GoalPauseState {
                            reason: GoalPauseReason::OperatorPaused,
                            description: None,
                            blockers: vec![]
                        }
                    )
                    .await
                    .unwrap(),
                GoalTransitionResult::Applied
            );
        }

        async fn cancel_epoch(&self) {
            assert_eq!(
                self.store
                    .finish_session_goal(
                        self.scope.task_id(),
                        self.scope.session_id(),
                        self.scope.execution_epoch(),
                        TaskStatus::Cancelled,
                        Some("cancelled by operator".into())
                    )
                    .await
                    .unwrap(),
                GoalTransitionResult::Applied
            );
        }
    }

    #[tokio::test]
    async fn launch_cleanup_fails_unreadable_epoch_before_returning() {
        for revoke in [false, true] {
            let mut fixture = launch_fixture().await.0;
            corrupt_task_record(&fixture.driver.inner.control_db, fixture.scope.task_id()).unwrap();
            let error = fixture.reject_launch(revoke).await;
            if !revoke {
                assert!(error.contains("depth"), "{error}");
            }
            assert!(!error.contains("settle Goal admission failure"), "{error}");
            assert_eq!(
                fixture.raw_launch_state(fixture.scope.task_id()),
                (
                    "failed".into(),
                    Some("executor_start_failed".into()),
                    fixture.scope.execution_epoch() + 1
                )
            );
            fixture.await_cleanup().await;
        }
    }

    #[tokio::test]
    async fn launch_cleanup_pauses_unreadable_dropped_epoch() {
        let mut fixture = launch_fixture().await.0;
        corrupt_task_record(&fixture.driver.inner.control_db, fixture.scope.task_id()).unwrap();
        drop(fixture.started.take().unwrap());
        fixture.await_cleanup().await;
        assert_eq!(
            fixture.raw_launch_state(fixture.scope.task_id()),
            ("paused".into(), None, fixture.scope.execution_epoch() + 1)
        );
        assert_eq!(
            fixture.goal().await.pause_reason,
            Some(GoalPauseReason::ExternalDependency)
        );
    }

    #[tokio::test]
    async fn launch_cleanup_handles_unreadable_saturated_epoch() {
        for cancelled in [true, false] {
            let mut fixture = saturated_launch().await;
            if cancelled {
                fixture.cancel_epoch().await;
            }
            let before = fixture.raw_launch_state(fixture.scope.task_id());
            corrupt_task_record(&fixture.driver.inner.control_db, fixture.scope.task_id()).unwrap();
            drop(fixture.started.take().unwrap());
            if cancelled {
                fixture
                    .restore_unreadable_winner(fixture.scope.task_id(), &before)
                    .await;
                let _ = fixture.supervisor.drain(&fixture.scope).await;
            }
            fixture.await_cleanup().await;
            assert_eq!(
                fixture.raw_launch_state(fixture.scope.task_id()),
                if cancelled {
                    before
                } else {
                    (
                        "failed".into(),
                        Some("executor_start_failed".into()),
                        i64::MAX,
                    )
                }
            );
        }
    }

    #[tokio::test]
    async fn launch_cleanup_retries_rejected_write_and_reports_both_causes() {
        let (mut fixture, fault) = launch_fixture().await;
        corrupt_task_record(&fixture.driver.inner.control_db, fixture.scope.task_id()).unwrap();
        fault.fail_write.store(true, Ordering::SeqCst);
        let message = fixture.reject_launch(true).await;
        assert_eq!(
            fixture.raw_launch_state(fixture.scope.task_id()).0,
            "running"
        );
        fixture.await_cleanup().await;
        assert!(
            message.contains("fixture failure write rejected"),
            "{message}"
        );
        assert!(
            message.contains("Goal cleanup recheck after") && message.contains("depth"),
            "{message}"
        );
        assert_eq!(fault.writes.load(Ordering::SeqCst), 2);
        assert_eq!(
            fixture.raw_launch_state(fixture.scope.task_id()),
            (
                "failed".into(),
                Some("executor_start_failed".into()),
                fixture.scope.execution_epoch() + 1
            )
        );
    }

    #[tokio::test]
    async fn launch_cleanup_accepts_verified_pause_after_rejected_write() {
        let (mut fixture, fault) = launch_fixture().await;
        fixture.pause_epoch().await;
        let before = fixture.raw_launch_state(fixture.scope.task_id());
        fault.fail_recheck.store(true, Ordering::SeqCst);
        fault.fail_write.store(true, Ordering::SeqCst);
        let message = fixture.reject_launch(true).await;
        fixture.await_cleanup().await;
        assert!(
            !message.contains("settle Goal admission failure"),
            "{message}"
        );
        assert_eq!(fault.writes.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.raw_launch_state(fixture.scope.task_id()), before);
        assert_eq!(
            fixture.goal().await.pause_reason,
            Some(GoalPauseReason::OperatorPaused)
        );
    }

    async fn replace_cancelled(
        config: &Config,
        driver: Arc<dyn GoalSessionDriver>,
        store: Arc<SqliteTaskStore>,
    ) -> anyhow::Result<String> {
        let settings = host_settings(config);
        let submission = GoalExecutionHost::new()
            .submit(
                &settings,
                matrix_ingress(),
                driver,
                GoalCommand::Start {
                    paused: false,
                    budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                    objective: "replace the settled cancelled goal".into(),
                },
            )
            .await?;
        let response = GoalController::new(store)
            .submit(&settings, &submission)
            .await?;
        let GoalResponse::Started(replacement) = response else {
            panic!("same-owner Start must replace the settled predecessor: {response:?}");
        };
        Ok(replacement.task_id)
    }

    #[tokio::test]
    async fn launch_cleanup_preserves_unreadable_winners() {
        enum Winner {
            Pause,
            Cancel,
            Resume,
            Replacement,
        }
        for explicit in [false, true] {
            for winner in [
                Winner::Pause,
                Winner::Cancel,
                Winner::Resume,
                Winner::Replacement,
            ] {
                let mut fixture = launch_fixture().await.0;
                let scope = &fixture.scope;
                match winner {
                    Winner::Pause => fixture.pause_epoch().await,
                    Winner::Cancel => fixture.cancel_epoch().await,
                    Winner::Resume => {
                        fixture.pause_epoch().await;
                        assert_eq!(
                            fixture
                                .store
                                .resume_session_goal(
                                    scope.task_id(),
                                    scope.session_id(),
                                    scope.execution_epoch() + 1,
                                    42,
                                    "test-boot"
                                )
                                .await
                                .unwrap(),
                            GoalTransitionResult::Applied
                        );
                    }
                    Winner::Replacement => {
                        fixture.cancel_epoch().await;
                        // Use an independent binding while the original command lease is held.
                        timeout(
                            Duration::from_secs(3),
                            replace_cancelled(
                                &fixture.config,
                                fixture.driver.inner.clone(),
                                fixture.store.clone(),
                            ),
                        )
                        .await
                        .unwrap()
                        .unwrap();
                    }
                }
                let task = fixture.task().await;
                let before = fixture.raw_launch_state(&task.id);
                let pause = fixture
                    .store
                    .get_goal_task(&task.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .pause_reason;
                corrupt_task_record(&fixture.driver.inner.control_db, &task.id).unwrap();
                if explicit {
                    fixture.reject_launch(true).await;
                } else {
                    drop(fixture.started.take().unwrap());
                }
                fixture.restore_unreadable_winner(&task.id, &before).await;
                assert_eq!(fixture.raw_launch_state(&task.id), before);
                assert_eq!(
                    fixture
                        .store
                        .get_goal_task(&task.id)
                        .await
                        .unwrap()
                        .unwrap()
                        .pause_reason,
                    pause
                );
                let scope = &fixture.scope;
                if matches!(winner, Winner::Resume | Winner::Replacement) {
                    let error = fixture.supervisor.drain(scope).await.unwrap_err();
                    // The retained error stays the original read fault. The
                    // unowned successor still prevents releasing custody.
                    assert!(format!("{error:#}").contains("depth"), "{error:#}");
                    assert!(fixture.supervisor.owns_scope(scope).await);
                    assert_eq!(fixture.raw_launch_state(&task.id), before);
                    assert!(!fixture.supervisor.try_retire().await);
                    let successor =
                        GoalExecutionScope::new(&task.id, scope.session_id(), task.execution_epoch)
                            .unwrap();
                    fixture.pause_scope(&successor).await;
                }
                let _ = fixture.supervisor.drain(scope).await;
                fixture.await_cleanup().await;
            }
        }
    }

    async fn gap_fixture(
        steps: usize,
        remaining: usize,
        hold: bool,
    ) -> (EngineFixture, Arc<WorkerFailure>) {
        let feedback = r#"{"decision":"continue","reason":"work remains","blockers":[]}"#;
        let mut fixture =
            EngineFixture::new(&["draft", "final"], &[feedback, SCRIPTED_COMPLETE], None).await;
        let fault = Arc::new(WorkerFailure::default());
        *fault.gap_read.lock().unwrap() = Some(GapRead {
            script: fixture.driver.script.clone(),
            steps,
            remaining,
            hold,
        });
        fixture.runtime = GoalRuntime::new(fault.registry(fixture.store.clone()));
        (fixture, fault)
    }

    #[tokio::test]
    async fn engine_lifecycle_read_failures_settle_only_after_a_parent_attempt() {
        let mut unsettled = Vec::new();
        // Probe every read in each gap without fixing the number of checks.
        for steps in [0, 3] {
            for read in 1.. {
                let (mut fixture, fault) = gap_fixture(steps, read, false).await;
                let result = timeout(Duration::from_secs(3), fixture.run())
                    .await
                    .unwrap();
                if fault.gap_read.lock().unwrap().is_some() {
                    assert_eq!(
                        result.unwrap(),
                        zeroclaw_goal::GoalExecutionOutcome::Completed
                    );
                    assert!(read > 1);
                    break;
                }
                let error = result.unwrap_err();
                assert!(format!("{error:#}").contains("fixture lifecycle read failed"));
                assert_eq!(fixture.steps().len(), steps);
                let state = fixture.raw_status_and_reason();
                let writes = fault.writes.load(Ordering::SeqCst);
                if steps == 0 {
                    assert_eq!(state, ("running".into(), None));
                    assert_eq!(writes, 0);
                } else if state != ("failed".into(), Some("lifecycle_persistence_failed".into()))
                    || writes != 1
                {
                    unsettled.push(read);
                }
            }
        }
        assert!(unsettled.is_empty(), "unsettled reads: {unsettled:?}");
    }

    #[tokio::test]
    async fn engine_control_queued_after_continue_fences_the_next_parent() {
        let (mut fixture, fault) = gap_fixture(3, 1, true).await;
        let checkpoint = GoalParentTurnCheckpoint::new();
        let store = fixture.store.clone();
        let scope = fixture.scope.clone();
        let run =
            fixture.run_at_checkpoint(Arc::new(ScriptedAccountingFactory), checkpoint.clone());
        let control = async {
            fault.entered.notified().await;
            let mut ticket = checkpoint.register_control().unwrap();
            fault.release.notify_one();
            ticket.wait_until_turn().await.unwrap();
            pause_scripted_goal(&store, &scope).await;
            ticket.complete();
        };
        let (result, ()) = timeout(Duration::from_secs(3), async { tokio::join!(run, control) })
            .await
            .unwrap();
        assert_eq!(result.unwrap(), zeroclaw_goal::GoalExecutionOutcome::Fenced);
        assert_eq!(fixture.task().await.status, TaskStatus::Paused);
        let goal = store.get_goal_task(scope.task_id()).await.unwrap().unwrap();
        assert_eq!(goal.pause_reason, Some(GoalPauseReason::OperatorPaused));
        assert_eq!(fixture.steps().len(), 3);
        assert_eq!(fault.writes.load(Ordering::SeqCst), 0);
    }

    async fn launch_fixture() -> (Fixture, Arc<WorkerFailure>) {
        let fault = Arc::new(WorkerFailure::default());
        let fixture = Fixture::new_with_registry(HeldTurn::Parent, None, None, false, |store| {
            fault.registry(store)
        })
        .await;
        (fixture, fault)
    }

    #[tokio::test]
    async fn acquisition_refusal_survives_failed_lifecycle_recheck() {
        for paused in [false, true] {
            let (mut fixture, fault) = launch_fixture().await;
            *fixture.driver.refuse_acquisition.lock().unwrap() = Some(fault.clone());
            fixture
                .supervisor
                .launch_after_response(&fixture.source, &mut fixture.started.take().unwrap())
                .await
                .unwrap();
            timeout(Duration::from_secs(3), fault.entered.notified())
                .await
                .expect("worker must attempt acquisition");
            if paused {
                fixture.pause_epoch().await;
            }
            fault.fail_recheck.store(true, Ordering::SeqCst);
            fault.release.notify_one();
            let error = timeout(
                Duration::from_secs(3),
                fixture.supervisor.drain(&fixture.scope),
            )
            .await
            .unwrap()
            .unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains("fixture acquisition refused"), "{message}");
            assert!(
                message.contains("fixture lifecycle read failed"),
                "{message}"
            );
            assert_eq!(fault.writes.load(Ordering::SeqCst), usize::from(!paused));
            if paused {
                assert_eq!(fixture.task().await.status, TaskStatus::Paused);
                assert_eq!(
                    fixture.goal().await.pause_reason,
                    Some(GoalPauseReason::OperatorPaused)
                );
            } else {
                assert_eq!(fixture.task().await.status, TaskStatus::Failed);
                assert_eq!(fixture.reason().await.as_deref(), Some("executor_failed"));
            }
        }
    }

    async fn hold_worker_objective() -> (Fixture, Arc<WorkerFailure>) {
        let (mut fixture, fault) = launch_fixture().await;
        fault.fail_objective.store(true, Ordering::SeqCst);
        fixture
            .supervisor
            .launch_after_response(&fixture.source, &mut fixture.started.take().unwrap())
            .await
            .unwrap();
        timeout(Duration::from_secs(3), fault.entered.notified())
            .await
            .expect("worker must reach objective lookup");
        (fixture, fault)
    }

    #[tokio::test]
    async fn worker_recheck_error_still_settles_or_reports_the_guarded_write_failure() {
        for reject_write in [false, true] {
            let (fixture, fault) = hold_worker_objective().await;
            fault.fail_recheck.store(true, Ordering::SeqCst);
            fault.fail_write.store(reject_write, Ordering::SeqCst);
            fault.release.notify_one();

            // A healthy drain can also fail a Running task. Check the worker's
            // own write and durable outcome before giving drain that chance.
            timeout(Duration::from_secs(3), fault.write_finished.notified())
                .await
                .expect("a failed read must not suppress the guarded failure write");
            assert_eq!(fault.writes.load(Ordering::SeqCst), 1);
            if reject_write {
                assert_eq!(fixture.task().await.status, TaskStatus::Running);
                assert_eq!(fixture.reason().await, None);
            } else {
                assert_eq!(fixture.task().await.status, TaskStatus::Failed);
                assert_eq!(fixture.reason().await.as_deref(), Some("executor_failed"));
            }
            let error = fixture.supervisor.drain(&fixture.scope).await.unwrap_err();
            let message = format!("{error:#}");
            assert!(
                message.contains("fixture objective lookup failed"),
                "{message}"
            );
            assert!(
                message.contains("fixture lifecycle read failed"),
                "{message}"
            );
            assert_eq!(
                message.contains("fixture failure write rejected"),
                reject_write
            );
            assert_eq!(
                fault.writes.load(Ordering::SeqCst),
                1 + usize::from(reject_write)
            );
            assert_eq!(fixture.task().await.status, TaskStatus::Failed);
            assert_eq!(fixture.reason().await.as_deref(), Some("executor_failed"));
            assert!(!fixture.supervisor.owns_scope(&fixture.scope).await);
        }
    }

    #[tokio::test]
    async fn worker_failure_preserves_newer_state_and_skips_writes_only_for_proven_fences() {
        for fail_read in [false, true] {
            for expected in [
                TaskStatus::Paused,
                TaskStatus::Cancelled,
                TaskStatus::Running,
            ] {
                let command = if expected == TaskStatus::Paused {
                    GoalCommand::Pause { immediate: true }
                } else {
                    GoalCommand::Cancel
                };
                let (fixture, fault) = hold_worker_objective().await;
                let transition = fixture
                    .supervisor
                    .submit(
                        &host_settings(&fixture.config),
                        matrix_ingress(),
                        fixture.driver.clone(),
                        command,
                    )
                    .await
                    .unwrap();
                drop(transition);
                // Keep the replacement admission alive until the old worker drains.
                let replacement = if expected == TaskStatus::Running {
                    Some(fixture.start_replacement().await)
                } else {
                    None
                };
                let current = fixture.task().await;
                assert_eq!(current.status, expected);
                assert_eq!(current.id != fixture.scope.task_id(), replacement.is_some());
                fault.fail_recheck.store(fail_read, Ordering::SeqCst);
                fault.release.notify_one();
                let error = fixture.supervisor.drain(&fixture.scope).await.unwrap_err();
                let message = format!("{error:#}");
                assert!(
                    message.contains("fixture objective lookup failed"),
                    "{message}"
                );
                assert_eq!(message.contains("fixture lifecycle read failed"), fail_read);
                assert_eq!(
                    message.contains("Goal failure lost its execution fence"),
                    fail_read
                );
                assert_eq!(fault.writes.load(Ordering::SeqCst), usize::from(fail_read));
                let after = fixture.task().await;
                assert_eq!(after.id, current.id);
                assert_eq!(after.execution_epoch, current.execution_epoch);
                assert_eq!(after.status, current.status);
            }
        }
    }

    async fn assert_missing_completion_is_terminal_after_racing_pause(
        point: MissingCompletionPausePoint,
    ) {
        let mut fixture = Fixture::new_with_registry(
            HeldTurn::Parent,
            Some(ScriptedFault::ParentPanic),
            None,
            false,
            |store| {
                Arc::new(ProjectionRaceRegistry {
                    store,
                    resume: Arc::new(ResumeAtProjection::default()),
                    admission_cleanup: None,
                    worker_failure: None,
                })
            },
        )
        .await;
        fixture.start().await;
        let hook = Arc::new(PauseDuringMissingCompletion {
            scope: fixture.scope.clone(),
            point,
            applied: AtomicBool::new(false),
        });
        fixture.driver.release.add_permits(1);
        let error = MISSING_COMPLETION_PAUSE
            .scope(hook.clone(), fixture.supervisor.drain(&fixture.scope))
            .await
            .unwrap_err();
        assert!(
            hook.applied.load(Ordering::SeqCst),
            "Pause hook did not fire"
        );
        assert!(format!("{error:#}").contains("stopped without reporting its completion"));
        let task = fixture.task().await;
        assert_eq!(task.id, fixture.scope.task_id());
        assert_eq!(task.status, TaskStatus::Failed);
        assert_eq!(task.execution_epoch, fixture.scope.execution_epoch() + 2);
        assert_eq!(fixture.reason().await.as_deref(), Some("executor_failed"));
        assert!(!fixture.supervisor.owns_scope(&fixture.scope).await);
    }

    #[tokio::test]
    async fn supervisor_missing_completion_remains_terminal_when_pause_wins_before_extension_read()
    {
        assert_missing_completion_is_terminal_after_racing_pause(
            MissingCompletionPausePoint::ExtensionRead,
        )
        .await;
    }

    #[tokio::test]
    async fn supervisor_missing_completion_remains_terminal_when_pause_wins_before_failure_write() {
        assert_missing_completion_is_terminal_after_racing_pause(
            MissingCompletionPausePoint::FailureWrite,
        )
        .await;
    }

    #[tokio::test]
    async fn supervisor_failed_pause_ack_allows_cancel_before_parent_settles() {
        let mut fixture = Fixture::new(
            HeldTurn::Parent,
            ScriptedFault::ParentError,
            Some(GoalAccountingState::OutcomeUnknown),
        )
        .await;
        fixture.start().await;
        let mut pause = fixture.pause().await;
        let failed_delivery = fixture
            .supervisor
            .pause_before_launch(&mut pause, GoalPauseReason::ExternalDependency);
        tokio::pin!(failed_delivery);
        // Start the failed acknowledgement handoff without releasing the model call.
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(failed_delivery.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;

        let settings = host_settings(&fixture.config);
        let cancel = timeout(
            Duration::from_secs(1),
            fixture.supervisor.submit(
                &settings,
                matrix_ingress(),
                fixture.driver.clone(),
                GoalCommand::Cancel,
            ),
        )
        .await;
        let mut cancel = match cancel {
            Ok(result) => result.unwrap(),
            Err(_) => {
                fixture.driver.release.add_permits(1);
                let _ = timeout(Duration::from_secs(1), failed_delivery.as_mut()).await;
                panic!("immediate Cancel waited for the worker after acknowledgement failure");
            }
        };
        assert!(matches!(
            cancel.response(),
            GoalResponse::TransitionPending(zeroclaw_goal::GoalPendingAction::Cancel)
        ));
        let cancelled = fixture.task().await;
        assert_eq!(cancelled.id, fixture.scope.task_id());
        assert_eq!(cancelled.status, TaskStatus::Cancelled);
        assert_eq!(
            cancelled.execution_epoch,
            fixture.scope.execution_epoch() + 2
        );
        assert_eq!(
            fixture.goal().await.pending_call_epoch,
            Some(fixture.scope.execution_epoch())
        );

        fixture.driver.release.add_permits(1);
        let (pause_result, cancel_result) = timeout(Duration::from_secs(1), async {
            tokio::join!(
                failed_delivery,
                fixture
                    .supervisor
                    .launch_after_response(&fixture.source, &mut cancel),
            )
        })
        .await
        .expect("both handoffs settle after the parent is released");
        pause_result.unwrap();
        let Some(GoalResponse::Cancelled(projection)) = cancel_result.unwrap() else {
            panic!("the winning command must return the final Cancelled receipt");
        };
        assert_eq!(projection.task_id, cancelled.id);
        assert_eq!(projection.execution_epoch, cancelled.execution_epoch);
        assert_eq!(
            projection.accounting_state,
            GoalAccountingState::OutcomeUnknown
        );
        assert_eq!(fixture.task().await.status, TaskStatus::Cancelled);
        assert!(fixture.goal().await.pending_call_id.is_none());
        assert!(!fixture.supervisor.owns_scope(&fixture.scope).await);
    }

    #[tokio::test]
    async fn supervisor_pause_then_cancel_settles_old_pending_operation_before_replacement() {
        let mut fixture = Fixture::new(
            HeldTurn::Parent,
            ScriptedFault::ParentPanic,
            Some(GoalAccountingState::OutcomeUnknown),
        )
        .await;
        fixture.start().await;
        let mut pause = fixture.pause().await;
        let pause_handoff = fixture
            .supervisor
            .launch_after_response(&fixture.source, &mut pause);
        tokio::pin!(pause_handoff);
        // Release the command lease while the admitted parent is still held.
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(pause_handoff.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        let mut cancel = fixture
            .supervisor
            .submit(
                &host_settings(&fixture.config),
                matrix_ingress(),
                fixture.driver.clone(),
                GoalCommand::Cancel,
            )
            .await
            .unwrap();
        assert!(matches!(
            cancel.response(),
            GoalResponse::TransitionPending(zeroclaw_goal::GoalPendingAction::Cancel)
        ));
        let cancelled = fixture.task().await;
        assert_eq!(cancelled.id, fixture.scope.task_id());
        assert_eq!(cancelled.status, TaskStatus::Cancelled);
        assert_eq!(
            cancelled.execution_epoch,
            fixture.scope.execution_epoch() + 2
        );
        let pending = fixture.goal().await;
        assert!(pending.pending_call_id.is_some());
        assert_eq!(
            pending.pending_call_epoch,
            Some(fixture.scope.execution_epoch())
        );

        fixture.driver.release.add_permits(1);
        let (pause_follow_up, cancel_follow_up) = tokio::join!(
            pause_handoff,
            fixture
                .supervisor
                .launch_after_response(&fixture.source, &mut cancel),
        );
        let pause_follow_up = pause_follow_up.unwrap();
        assert!(
            pause_follow_up.is_none(),
            "the superseded Pause must not report the winning Cancel: {pause_follow_up:?}"
        );
        let cancel_follow_up = cancel_follow_up.unwrap();
        let Some(GoalResponse::Cancelled(projection)) = cancel_follow_up else {
            panic!("the winning Cancel must report its exact outcome: {cancel_follow_up:?}");
        };
        assert_eq!(projection.task_id, cancelled.id);
        assert_eq!(projection.status, TaskStatus::Cancelled);
        assert_eq!(projection.execution_epoch, cancelled.execution_epoch);
        assert_eq!(
            projection.accounting_state,
            GoalAccountingState::OutcomeUnknown
        );
        let task = fixture.task().await;
        assert_eq!(task.id, cancelled.id);
        assert_eq!(task.status, TaskStatus::Cancelled);
        assert_eq!(task.execution_epoch, cancelled.execution_epoch);
        let settled = fixture.goal().await;
        assert_eq!(
            settled.accounting_state,
            GoalAccountingState::OutcomeUnknown
        );
        assert!(settled.pending_call_id.is_none());
        assert!(settled.pending_call_epoch.is_none());
        assert!(!fixture.supervisor.owns_scope(&fixture.scope).await);

        let mut replacement = fixture.start_replacement().await;
        assert!(matches!(replacement.response(), GoalResponse::Started(_)));
        let current = fixture.task().await;
        assert_ne!(current.id, cancelled.id);
        assert_eq!(current.status, TaskStatus::Running);
        assert_eq!(current.execution_epoch, 1);
        fixture
            .supervisor
            .pause_before_launch(&mut replacement, GoalPauseReason::OperatorPaused)
            .await
            .unwrap();
    }
}

const SCRIPTED_COMPLETE: &str =
    r#"{"decision":"complete","reason":"all criteria met","blockers":[]}"#;

fn real_goal_accounting(
    fixture: &EngineFixture,
) -> (
    Arc<zeroclaw_config::cost::CostTracker>,
    Arc<zeroclaw_runtime::goal_accounting::RuntimeGoalOperationAccountingFactory>,
) {
    goal_accounting_with_rates(fixture, Default::default())
}

fn goal_accounting_with_rates(
    fixture: &EngineFixture,
    rates: zeroclaw_runtime::agent::cost::ModelProviderPricing,
) -> (
    Arc<zeroclaw_config::cost::CostTracker>,
    Arc<zeroclaw_runtime::goal_accounting::RuntimeGoalOperationAccountingFactory>,
) {
    let tracker = Arc::new(
        zeroclaw_config::cost::CostTracker::new(
            zeroclaw_config::schema::CostConfig {
                enabled: false,
                ..Default::default()
            },
            fixture._directory.path(),
        )
        .unwrap(),
    );
    let pricer = Arc::new(
        zeroclaw_runtime::goal_accounting::ModelProviderGoalUsagePricer::new(Arc::new(rates)),
    );
    let factory = Arc::new(
        zeroclaw_runtime::goal_accounting::RuntimeGoalOperationAccountingFactory::new(
            fixture.store.clone() as Arc<dyn GoalTaskRegistry>,
            Arc::clone(&tracker),
            "main",
            pricer,
        )
        .unwrap(),
    );
    (tracker, factory)
}

const SUMMARY_OPERATION: usize = 3;
const COMPACTION_OPERATION: usize = 4;
const TRIM_INPUT: u64 = 120_000;
const SETTLEMENT_DETAIL: &str = "fixture settlement outcome uncertain after commit";
const SUMMARY_RELEASE_DETAIL: &str = "fixture release outcome uncertain after commit";

#[derive(Clone, Copy, Debug)]
enum SummaryAccountingFault {
    None,
    SettlementReportsFailure,
    ReleaseReportsFailure,
    LedgerUnreadable,
}

impl SummaryAccountingFault {
    fn assert_diagnostic(self, error: &anyhow::Error, detail: &str, summary: bool) {
        let release = matches!(self, Self::ReleaseReportsFailure);
        let diagnostic = if release || summary {
            format!("{error:#}")
        } else {
            error.to_string()
        };
        assert_eq!(diagnostic.matches(detail).count(), 1, "{diagnostic}");
        if release {
            assert!(
                error
                    .chain()
                    .any(|cause| cause.is::<zeroclaw_goal::accounting::GoalBudgetExhausted>())
            );
            assert!(!diagnostic.contains("original operation error"));
        }
    }

    fn terminal_reason(self) -> &'static str {
        match self {
            Self::ReleaseReportsFailure | Self::SettlementReportsFailure => {
                "accounting_outcome_unknown"
            }
            Self::LedgerUnreadable => "accounting_missing_or_invalid",
            Self::None => panic!("successful accounting has no failure reason"),
        }
    }
}

struct SummaryAccountingProbe {
    operation: usize,
    settlements: AtomicUsize,
    read_detail: StdMutex<Option<String>>,
    fault: SummaryAccountingFault,
    store: Arc<SqliteTaskStore>,
    ledger_file: PathBuf,
    admissions: AtomicUsize,
    dispatches: AtomicUsize,
    releases: AtomicUsize,
}

impl SummaryAccountingProbe {
    fn new(fixture: &EngineFixture, operation: usize, fault: SummaryAccountingFault) -> Arc<Self> {
        Arc::new(Self {
            operation,
            fault,
            store: Arc::clone(&fixture.store),
            ledger_file: fixture.driver.ledger_file.clone(),
            admissions: AtomicUsize::new(0),
            dispatches: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
            settlements: AtomicUsize::new(0),
            read_detail: StdMutex::new(None),
        })
    }
}

struct SummaryFaultFactory {
    inner: Arc<zeroclaw_runtime::goal_accounting::RuntimeGoalOperationAccountingFactory>,
    probe: Arc<SummaryAccountingProbe>,
}

/// Uses real accounting and injects one fault at the final-summary operation.
struct SummaryFaultAccounting {
    inner: Arc<dyn GoalOperationAccounting>,
    scope: GoalExecutionScope,
    probe: Arc<SummaryAccountingProbe>,
}

impl GoalOperationAccountingFactory for SummaryFaultFactory {
    fn for_scope(&self, scope: GoalExecutionScope) -> Arc<dyn GoalOperationAccounting> {
        Arc::new(SummaryFaultAccounting {
            inner: self.inner.for_scope(scope.clone()),
            scope,
            probe: Arc::clone(&self.probe),
        })
    }
}

#[async_trait]
impl GoalOperationAccounting for SummaryFaultAccounting {
    async fn admit(&self, request: GoalOperationRequest) -> anyhow::Result<()> {
        let admission = self.probe.admissions.fetch_add(1, Ordering::SeqCst) + 1;
        if admission == self.probe.operation
            && matches!(self.probe.fault, SummaryAccountingFault::LedgerUnreadable)
        {
            use std::io::{Seek as _, SeekFrom, Write as _};

            // Windows append-only handles cannot truncate the injected tail during recovery.
            let mut ledger = std::fs::OpenOptions::new()
                .write(true)
                .open(&self.probe.ledger_file)
                .expect("open the existing usage ledger for fault injection");
            let valid_len = ledger
                .seek(SeekFrom::End(0))
                .expect("seek to the end of the valid usage ledger");
            ledger
                .write_all(b"{\"partial\":")
                .expect("inject an incomplete usage record");
            let result = self.inner.admit(request).await;
            if self.probe.operation == COMPACTION_OPERATION {
                ledger
                    .set_len(valid_len)
                    .expect("restore the usage ledger after the failed admission");
                let error = result
                    .as_ref()
                    .expect_err("reject the incomplete usage record");
                assert!(
                    error.root_cause().is::<serde_json::Error>(),
                    "expected a ledger JSON parse failure: {error:#}"
                );
                *self.probe.read_detail.lock().unwrap() = Some(format!("{:#}", error.root_cause()));
            }
            return result;
        }
        self.inner.admit(request).await
    }

    fn admission_guard(&self) -> anyhow::Result<zeroclaw_goal::accounting::GoalOperationGuard> {
        self.inner.admission_guard()
    }

    fn mark_dispatch_entered(&self) {
        self.inner.mark_dispatch_entered();
    }

    fn set_abandonment_settlement(
        &self,
        source: zeroclaw_goal::accounting::GoalAbandonmentSettlement,
    ) {
        self.inner.set_abandonment_settlement(source);
    }

    async fn quiesce(&self) {
        self.inner.quiesce().await;
    }

    fn unsettled_failure(&self) -> Option<GoalAccountingFailure> {
        self.inner.unsettled_failure()
    }

    async fn begin_dispatch(&self) -> anyhow::Result<zeroclaw_goal::task::GoalDispatchStart> {
        let dispatch = self.probe.dispatches.fetch_add(1, Ordering::SeqCst) + 1;
        if dispatch == self.probe.operation
            && matches!(
                self.probe.fault,
                SummaryAccountingFault::ReleaseReportsFailure
            )
        {
            assert_eq!(
                self.probe
                    .store
                    .update_session_goal_limits(
                        self.scope.task_id(),
                        self.scope.session_id(),
                        self.scope.execution_epoch(),
                        Some(20),
                        None,
                    )
                    .await?,
                GoalTransitionResult::Applied
            );
        }
        self.inner.begin_dispatch().await
    }

    async fn settle(&self, settlement: GoalOperationSettlement) -> anyhow::Result<()> {
        let count = self.probe.settlements.fetch_add(1, Ordering::SeqCst) + 1;
        self.inner.settle(settlement).await?;
        if count == self.probe.operation
            && matches!(
                self.probe.fault,
                SummaryAccountingFault::SettlementReportsFailure
            )
        {
            anyhow::bail!(SETTLEMENT_DETAIL);
        }
        Ok(())
    }

    async fn release_unstarted(&self) -> anyhow::Result<()> {
        self.probe.releases.fetch_add(1, Ordering::SeqCst);
        self.inner.release_unstarted().await?;
        match self.probe.fault {
            SummaryAccountingFault::ReleaseReportsFailure => {
                if self.probe.operation == COMPACTION_OPERATION {
                    assert_eq!(
                        self.probe
                            .store
                            .update_session_goal_limits(
                                self.scope.task_id(),
                                self.scope.session_id(),
                                self.scope.execution_epoch(),
                                Some(100),
                                None
                            )
                            .await?,
                        GoalTransitionResult::Applied
                    );
                }
                anyhow::bail!(SUMMARY_RELEASE_DETAIL)
            }
            _ => Ok(()),
        }
    }

    async fn pricing_complete(&self) -> anyhow::Result<bool> {
        self.inner.pricing_complete().await
    }
}

async fn check_verifier_total(tokens: Option<u64>, cost: Option<f64>, overflow: bool, pause: bool) {
    for ingress in [matrix_ingress(), zerocode_ingress("main")] {
        check_verifier_total_for_ingress(ingress, tokens, cost, overflow, pause).await;
    }
}

async fn check_verifier_total_for_ingress(
    ingress: GoalIngressContext,
    tokens: Option<u64>,
    cost: Option<f64>,
    overflow: bool,
    pause: bool,
) {
    let verifier_input = u64::MAX - 5 + u64::from(overflow);
    let mut fixture = EngineFixture::with_ingress(
        &["candidate"],
        &[SCRIPTED_COMPLETE],
        Some(ScriptedFault::ConversationAttribution {
            verifier_input,
            pause,
        }),
        ingress,
    )
    .await;
    let scope = &fixture.scope;
    assert_eq!(
        fixture
            .store
            .update_session_goal_limits(
                scope.task_id(),
                scope.session_id(),
                scope.execution_epoch(),
                tokens,
                cost,
            )
            .await
            .unwrap(),
        GoalTransitionResult::Applied
    );
    let rates = ["primary", "fallback", "verifier"]
        .into_iter()
        .map(|provider| {
            (
                provider.to_owned(),
                std::collections::HashMap::from([
                    ("model.input".to_owned(), 1.0),
                    ("model.output".to_owned(), 2.0),
                ]),
            )
        })
        .collect();
    let (tracker, factory) = goal_accounting_with_rates(&fixture, rates);
    // One unrelated token would make even the exact-MAX control overflow
    // if admission used the session total instead of the bound task.
    tracker
        .record_scoped_usage_batch_with_owned_task_and_provider_attribution(
            vec![(
                zeroclaw_config::cost::types::TokenUsage::new("model", 1, 0, 0, 0.0, 0.0, 0.0),
                "primary".into(),
            )],
            Some("main"),
            Some("other-task".into()),
            None,
        )
        .unwrap();
    let result = fixture.run_with_factory(factory).await;
    let scope = &fixture.scope;
    let goal = fixture
        .store
        .get_goal_task(scope.task_id())
        .await
        .unwrap()
        .unwrap();
    assert!(goal.pending_call_id.is_none() && goal.pending_call_epoch.is_none());
    assert_eq!(
        fixture
            .history()
            .iter()
            .filter(|(_, text)| text == "candidate")
            .count(),
        1
    );
    let records = fixture.cost_records();
    assert_eq!(records.len(), 4);
    assert_eq!(records[0].task_id.as_deref(), Some("other-task"));
    let amounts = records
        .into_iter()
        .filter(|row| row.task_id.as_deref() == Some(scope.task_id()))
        .map(|row| row.usage.total_tokens)
        .collect::<Vec<_>>();
    assert_eq!(amounts, [2, 2, verifier_input + 1]);
    let totals = tracker.get_strict_usage_totals_for_task_with_pricing(scope.task_id());
    if overflow {
        assert!(totals.is_err());
        assert_eq!(
            goal.accounting_state,
            GoalAccountingState::Invalid,
            "{result:?}"
        );
        assert!(result.is_err());
        assert_eq!(fixture.task().await.status, TaskStatus::Failed);
        assert_eq!(
            fixture.reason().await.as_deref(),
            Some("accounting_missing_or_invalid")
        );
    } else {
        let (tokens, _, priced) = totals.unwrap();
        assert_eq!(tokens, u64::MAX);
        assert!(priced);
        assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
        assert_eq!(
            result.unwrap(),
            zeroclaw_goal::GoalExecutionOutcome::Completed
        );
    }
}

#[tokio::test]
async fn verifier_total_unlimited() {
    check_verifier_total(None, None, false, false).await;
    check_verifier_total(None, None, true, false).await;
}

#[tokio::test]
async fn verifier_total_token_limit_allows_representable_overshoot() {
    check_verifier_total(Some(100), None, false, false).await;
    check_verifier_total(Some(100), None, true, false).await;
}

#[tokio::test]
async fn verifier_total_cost_limit_preserves_invalid_state() {
    check_verifier_total(None, Some(1.0), false, false).await;
    check_verifier_total(None, Some(1.0), true, false).await;
}

#[tokio::test]
async fn verifier_total_overflow_fails_the_immediate_pause() {
    check_verifier_total(None, None, true, true).await;
}

#[tokio::test]
async fn engine_records_conversation_for_parent_fallback_and_verifier() {
    for conflicting in [false, true] {
        let mut fixture = EngineFixture::with_ingress(
            &["candidate"],
            &[SCRIPTED_COMPLETE],
            Some(ScriptedFault::ConversationAttribution {
                verifier_input: 1,
                pause: false,
            }),
            zerocode_ingress("main"),
        )
        .await;
        let (_tracker, factory) = real_goal_accounting(&fixture);
        let outcome = zeroclaw_api::TOOL_LOOP_SESSION_ID
            .scope(
                conflicting.then(|| "other-session".to_owned()),
                zeroclaw_api::TOOL_LOOP_SESSION_KEY.scope(
                    conflicting.then(|| "other-key".to_owned()),
                    fixture.run_with_factory(factory),
                ),
            )
            .await
            .unwrap();
        assert_eq!(outcome, zeroclaw_goal::GoalExecutionOutcome::Completed);
        let records = fixture.cost_records();
        assert_eq!(records.len(), 3);
        assert_eq!(
            records
                .iter()
                .map(|row| row.provider_ref.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("primary"), Some("fallback"), Some("verifier")]
        );
        for record in records {
            assert_eq!(record.conversation_id.as_deref(), Some("same-live-session"));
        }
    }
}

#[tokio::test]
async fn engine_dropped_settlement_retains_conversation() {
    let mut fixture = EngineFixture::with_ingress(
        &["candidate"],
        &[SCRIPTED_COMPLETE],
        Some(ScriptedFault::DropSettlement),
        zerocode_ingress("main"),
    )
    .await;
    let (_tracker, factory) = real_goal_accounting(&fixture);
    let outcome = fixture.run_with_factory(factory).await.unwrap();
    assert_eq!(outcome, zeroclaw_goal::GoalExecutionOutcome::Completed);
    let records = fixture.cost_records();
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].conversation_id.as_deref(),
        Some("same-live-session")
    );
}

#[tokio::test]
async fn engine_surfaces_abandoned_real_accountant_ledger_failure_before_verifier() {
    let mut fixture = EngineFixture::new(
        &["candidate"],
        &[],
        Some(ScriptedFault::AbandonWithBlockedLedger),
    )
    .await;
    let (_tracker, factory) = real_goal_accounting(&fixture);
    let error = fixture.run_with_factory(factory).await.unwrap_err();
    assert!(format!("{error:#}").contains("cost storage"));
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_outcome_unknown")
    );
    assert!(
        !fixture
            .steps()
            .iter()
            .any(|step| matches!(step, ScriptedStep::Verifier(_)))
    );
}

#[tokio::test]
async fn engine_waits_for_dropped_real_settlement_before_verifying() {
    let mut fixture = EngineFixture::new(
        &["candidate"],
        &[SCRIPTED_COMPLETE],
        Some(ScriptedFault::DropSettlement),
    )
    .await;
    let (tracker, factory) = real_goal_accounting(&fixture);
    let outcome = fixture.run_with_factory(factory).await.unwrap();
    assert_eq!(outcome, zeroclaw_goal::GoalExecutionOutcome::Completed);
    assert!(
        fixture
            .steps()
            .iter()
            .any(|step| matches!(step, ScriptedStep::Verifier(_)))
    );
    assert_eq!(
        tracker
            .get_strict_usage_totals_for_task_with_pricing(fixture.scope.task_id())
            .unwrap()
            .0,
        12
    );
    assert_eq!(
        std::fs::read_to_string(&fixture.driver.ledger_file)
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[tokio::test]
async fn engine_persists_a_verified_candidate_before_completing() {
    // Completion follows the single durable candidate append and verifier.
    let mut fixture = EngineFixture::new(&["final answer"], &[SCRIPTED_COMPLETE], None).await;
    assert_eq!(
        fixture.run().await.unwrap(),
        zeroclaw_goal::GoalExecutionOutcome::Completed
    );
    assert_eq!(
        fixture.steps(),
        vec![
            ScriptedStep::Parent(Vec::new()),
            ScriptedStep::Append(
                "final answer".into(),
                TaskStatus::Running,
                fixture.scope.execution_epoch()
            ),
            ScriptedStep::Verifier("final answer".into()),
        ]
    );
    assert_eq!(fixture.task().await.status, TaskStatus::Completed);
    assert_eq!(
        fixture.history(),
        vec![("assistant".into(), "final answer".into())]
    );
}

#[tokio::test]
async fn engine_task_read_failure_after_append_fails_the_epoch() {
    let mut fixture = EngineFixture::new(
        &["answer"],
        &[],
        Some(ScriptedFault::CorruptTaskAfterAppend),
    )
    .await;
    let error = fixture.run().await.unwrap_err();
    assert!(format!("{error:#}").contains("failed to read Goal lifecycle after an operation"));
    assert_eq!(
        fixture.steps(),
        vec![
            ScriptedStep::Parent(Vec::new()),
            ScriptedStep::Append(
                "answer".into(),
                TaskStatus::Running,
                fixture.scope.execution_epoch()
            ),
        ]
    );
    assert_eq!(
        fixture.raw_status_and_reason(),
        ("failed".into(), Some("lifecycle_persistence_failed".into()))
    );
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("lifecycle_persistence_failed")
    );
}

#[tokio::test]
async fn engine_task_read_failure_after_continue_fails_before_another_parent() {
    let feedback = r#"{"decision":"continue","reason":"work remains","blockers":[]}"#;
    let mut fixture = EngineFixture::new(
        &["answer"],
        &[feedback],
        Some(ScriptedFault::CorruptTaskAfterContinue),
    )
    .await;
    let error = fixture.run().await.unwrap_err();
    assert!(format!("{error:#}").contains("failed to read Goal lifecycle after an operation"));
    assert_eq!(
        fixture.steps(),
        vec![
            ScriptedStep::Parent(Vec::new()),
            ScriptedStep::Append(
                "answer".into(),
                TaskStatus::Running,
                fixture.scope.execution_epoch()
            ),
            ScriptedStep::Verifier("answer".into()),
        ]
    );
    assert_eq!(
        fixture.raw_status_and_reason(),
        ("failed".into(), Some("lifecycle_persistence_failed".into()))
    );
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("lifecycle_persistence_failed")
    );
}

#[tokio::test]
async fn engine_completion_write_failure_fails_the_epoch() {
    let mut fixture = EngineFixture::new(&["answer"], &[SCRIPTED_COMPLETE], None).await;
    fixture.reject_status_write("completed");
    let error = fixture.run().await.unwrap_err();
    let rendered = format!("{error:#}");
    assert!(rendered.contains("failed to record Goal completion"));
    assert!(rendered.contains("fixture status write failed"));
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("lifecycle_persistence_failed")
    );
}

#[tokio::test]
async fn engine_verifier_pause_write_failure_fails_the_epoch() {
    let blocked = r#"{"decision":"blocked","reason":"choice required","blockers":[{"kind":"needs_user_input","message":"Choose one"}]}"#;
    let mut fixture = EngineFixture::new(&["Choose one"], &[blocked], None).await;
    fixture.reject_status_write("paused");
    let error = fixture.run().await.unwrap_err();
    let rendered = format!("{error:#}");
    assert!(rendered.contains("failed to record Goal verifier pause"));
    assert!(rendered.contains("fixture status write failed"));
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("lifecycle_persistence_failed")
    );
}

#[tokio::test]
async fn engine_blocked_verifier_does_not_replace_winning_operator_pause() {
    let blocked = r#"{"decision":"blocked","reason":"choice required","blockers":[{"kind":"needs_user_input","message":"Choose one"}]}"#;
    let mut fixture = EngineFixture::new(
        &["Choose one"],
        &[blocked],
        Some(ScriptedFault::PauseDuringVerifier),
    )
    .await;
    assert_eq!(
        fixture.run().await.unwrap(),
        zeroclaw_goal::GoalExecutionOutcome::Fenced
    );
    assert_eq!(fixture.task().await.status, TaskStatus::Paused);
    assert_eq!(
        fixture
            .store
            .get_goal_task(fixture.scope.task_id())
            .await
            .unwrap()
            .unwrap()
            .pause_reason,
        Some(GoalPauseReason::OperatorPaused)
    );
    assert!(fixture.reason().await.is_none());
    assert_eq!(
        fixture.history(),
        vec![("assistant".into(), "Choose one".into())]
    );
}

#[tokio::test]
async fn engine_candidate_persistence_failure_fails_without_verifying_or_completing() {
    // An append failure ends the exact Goal without admitting its verifier.
    let mut fixture = EngineFixture::new(&["answer"], &[], Some(ScriptedFault::FailAppend)).await;
    let error = fixture.run().await.unwrap_err();
    assert!(format!("{error:#}").contains("fixture append failed"));
    assert_eq!(fixture.steps(), vec![ScriptedStep::Parent(Vec::new())]);
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("candidate_persistence_failed")
    );
    assert!(fixture.history().is_empty());
}

#[tokio::test]
async fn engine_empty_candidate_keeps_its_error_when_pause_wins() {
    let mut fixture =
        EngineFixture::new(&[""], &[], Some(ScriptedFault::PauseThenEmptyParent)).await;
    let error = fixture.run().await.unwrap_err();
    let chain = format!("{error:#}");
    assert!(chain.contains("Goal parent returned an empty candidate"));
    assert!(chain.contains("Goal failure lost its execution fence"));
    assert_eq!(fixture.task().await.status, TaskStatus::Paused);
}

#[tokio::test]
async fn engine_rejects_malformed_verifier_shapes_after_one_append() {
    for raw in [
        r#"["complete","done",[]]"#,
        r#"["continue","again",[]]"#,
        r#"{"decision":"blocked","reason":"wait","blockers":[["needs_user_input","choose",{}]]}"#,
        r#"{"decision":{"complete":null},"reason":"done","blockers":[]}"#,
        r#"{"decision":"complete","reason":"done"}"#,
    ] {
        for ingress in [matrix_ingress(), zerocode_ingress("main")] {
            let mut fixture = EngineFixture::with_ingress(
                &["answer", "extra"],
                &[raw, SCRIPTED_COMPLETE],
                None,
                ingress,
            )
            .await;
            let error = fixture.run().await.unwrap_err();
            assert!(
                format!("{error:#}").contains("Goal verifier response is invalid"),
                "{raw}"
            );
            assert_eq!(fixture.task().await.status, TaskStatus::Failed);
            assert_eq!(
                fixture.reason().await.as_deref(),
                Some("verifier_protocol_invalid")
            );
            assert_eq!(
                fixture.steps(),
                vec![
                    ScriptedStep::Parent(Vec::new()),
                    ScriptedStep::Append(
                        "answer".into(),
                        TaskStatus::Running,
                        fixture.scope.execution_epoch()
                    ),
                    ScriptedStep::Verifier("answer".into()),
                ]
            );
            assert_eq!(
                fixture.history(),
                vec![("assistant".into(), "answer".into())]
            );
        }
    }
}

#[tokio::test]
async fn engine_invalid_verifier_keeps_its_error_when_pause_wins() {
    let mut fixture = EngineFixture::new(
        &["answer"],
        &["not valid JSON"],
        Some(ScriptedFault::PauseDuringVerifier),
    )
    .await;
    let error = fixture.run().await.unwrap_err();
    let chain = format!("{error:#}");
    assert!(chain.contains("Goal verifier response is invalid"));
    assert!(chain.contains("Goal failure lost its execution fence"));
    assert_eq!(fixture.task().await.status, TaskStatus::Paused);
}

#[tokio::test]
async fn engine_unavailable_pricing_keeps_its_error_when_pause_wins() {
    let mut fixture = EngineFixture::new(&["answer"], &[], None).await;
    assert_eq!(
        fixture
            .store
            .update_session_goal_limits(
                fixture.scope.task_id(),
                fixture.scope.session_id(),
                fixture.scope.execution_epoch(),
                Some(100),
                Some(1.0),
            )
            .await
            .unwrap(),
        GoalTransitionResult::Applied
    );
    let factory = Arc::new(PauseDuringPricingFactory(Arc::clone(&fixture.store)));
    let error = fixture.run_with_factory(factory).await.unwrap_err();
    let chain = format!("{error:#}");
    assert!(chain.contains("Goal cost budget lacks complete pricing for actual provider usage"));
    assert!(chain.contains("Goal failure lost its execution fence"));
    assert_eq!(fixture.task().await.status, TaskStatus::Paused);
}

#[tokio::test]
async fn engine_pause_during_candidate_persistence_keeps_the_candidate_and_never_completes() {
    // A winning pause keeps the appended answer and prevents verifier admission.
    let mut fixture =
        EngineFixture::new(&["answer"], &[], Some(ScriptedFault::PauseDuringAppend)).await;
    assert_eq!(
        fixture.run().await.unwrap(),
        zeroclaw_goal::GoalExecutionOutcome::Fenced
    );
    assert_eq!(
        fixture.steps(),
        vec![
            ScriptedStep::Parent(Vec::new()),
            ScriptedStep::Append(
                "answer".into(),
                TaskStatus::Running,
                fixture.scope.execution_epoch()
            ),
        ]
    );
    assert_eq!(fixture.task().await.status, TaskStatus::Paused);
    assert_eq!(
        fixture.history(),
        vec![("assistant".into(), "answer".into())]
    );
}

#[tokio::test]
async fn engine_pause_during_verification_keeps_the_persisted_candidate_and_never_completes() {
    // A pause committed during verification cannot be overwritten by completion.
    let mut fixture = EngineFixture::new(
        &["answer"],
        &[SCRIPTED_COMPLETE],
        Some(ScriptedFault::PauseDuringVerifier),
    )
    .await;
    assert_eq!(
        fixture.run().await.unwrap(),
        zeroclaw_goal::GoalExecutionOutcome::Fenced
    );
    assert_eq!(
        fixture.steps(),
        vec![
            ScriptedStep::Parent(Vec::new()),
            ScriptedStep::Append(
                "answer".into(),
                TaskStatus::Running,
                fixture.scope.execution_epoch()
            ),
            ScriptedStep::Verifier("answer".into()),
        ]
    );
    assert_eq!(fixture.task().await.status, TaskStatus::Paused);
    assert_eq!(
        fixture.history(),
        vec![("assistant".into(), "answer".into())]
    );
}

#[tokio::test]
async fn engine_blocked_question_is_persisted_before_pause_and_retained_on_resume() {
    // Resume reads the durable question and appends its response before new work.
    let payload = serde_json::json!({"options": ["A", "B"]});
    let blocked = serde_json::json!({"decision": "blocked", "reason": "choice required", "blockers": [{"kind": "needs_user_input", "message": "Choose A or B?", "payload": payload}]}).to_string();
    let mut fixture = EngineFixture::new(
        &["Choose A or B?", "Done with B"],
        &[&blocked, SCRIPTED_COMPLETE],
        None,
    )
    .await;
    assert_eq!(
        fixture.run().await.unwrap(),
        zeroclaw_goal::GoalExecutionOutcome::VerifierBlocked
    );
    assert_eq!(fixture.task().await.status, TaskStatus::Paused);
    let goal = fixture
        .store
        .get_goal_task(fixture.scope.task_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(goal.pause_reason, Some(GoalPauseReason::NeedsUserInput));
    assert_eq!(goal.blockers[0].payload.as_ref(), Some(&payload));
    assert_eq!(
        fixture.history(),
        vec![("assistant".into(), "Choose A or B?".into())]
    );
    let (_, request) = fixture
        .runtime
        .submit(
            &host_settings(&fixture.config),
            matrix_ingress(),
            fixture.driver.clone(),
            GoalCommand::Resume {
                response: Some("B".into()),
            },
        )
        .await
        .unwrap()
        .into_parts();
    let request = request.unwrap();
    fixture.scope = request.scope().clone();
    fixture.request = Some(request);
    assert_eq!(
        fixture.run().await.unwrap(),
        zeroclaw_goal::GoalExecutionOutcome::Completed
    );
    let steps = fixture.steps();
    assert!(
        matches!(&steps[1], ScriptedStep::Append(text, TaskStatus::Running, _) if text == "Choose A or B?")
    );
    assert_eq!(steps[3], ScriptedStep::Resume("B".into()));
    assert_eq!(
        steps[4],
        ScriptedStep::Parent(vec![
            ("assistant".into(), "Choose A or B?".into()),
            ("user".into(), "B".into())
        ])
    );
    assert!(
        matches!(&steps[5], ScriptedStep::Append(text, TaskStatus::Running, _) if text == "Done with B")
    );
    assert_eq!(
        fixture.history(),
        vec![
            ("assistant".into(), "Choose A or B?".into()),
            ("user".into(), "B".into()),
            ("assistant".into(), "Done with B".into())
        ]
    );
}

#[tokio::test]
async fn engine_persists_each_continued_candidate_in_order() {
    // Continued answers persist once while feedback remains only working context.
    let feedback =
        r#"{"decision":"continue","reason":"finish the remaining criterion","blockers":[]}"#;
    let mut fixture = EngineFixture::new(
        &["draft one", "final answer"],
        &[feedback, SCRIPTED_COMPLETE],
        None,
    )
    .await;
    assert_eq!(
        fixture.run().await.unwrap(),
        zeroclaw_goal::GoalExecutionOutcome::Completed
    );
    let steps = fixture.steps();
    let appended: Vec<_> = steps
        .iter()
        .filter_map(|step| match step {
            ScriptedStep::Append(text, _, _) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(appended, vec!["draft one", "final answer"]);
    let ScriptedStep::Parent(history) = &steps[3] else {
        panic!("expected the second parent turn");
    };
    assert_eq!(
        history[history.len() - 2],
        ("assistant".into(), "draft one".into())
    );
    assert_eq!(history.last().unwrap().0, "user");
    assert!(
        history
            .last()
            .unwrap()
            .1
            .contains("finish the remaining criterion")
    );
    assert_eq!(fixture.task().await.status, TaskStatus::Completed);
    assert_eq!(
        fixture.history(),
        vec![
            ("assistant".into(), "draft one".into()),
            ("assistant".into(), "final answer".into())
        ]
    );
}

#[tokio::test]
async fn engine_parent_accounting_failure_fails_as_accounting_with_its_diagnostic() {
    // Context layers preserve typed classification and the original diagnostic.
    let mut fixture =
        EngineFixture::new(&[], &[], Some(ScriptedFault::ParentAccountingFailure)).await;
    let error = fixture.run().await.unwrap_err();
    let rendered = format!("{error:#}");
    assert!(rendered.contains("fixture pricing failed"));
    assert!(!rendered.contains("Goal parent operation failed"));
    assert!(
        error
            .chain()
            .any(|cause| cause.is::<GoalAccountingFailure>())
    );
    assert_eq!(fixture.steps(), vec![ScriptedStep::Parent(Vec::new())]);
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_missing_or_invalid")
    );
}

#[tokio::test]
async fn engine_checked_spend_refusal_pauses_parent_and_verifier_without_successor() {
    for verifier in [false, true] {
        let fault = if verifier {
            ScriptedFault::VerifierSpendRefusal(SpendRefusalCase::Clean)
        } else {
            ScriptedFault::ParentSpendRefusal(SpendRefusalCase::Clean)
        };
        let mut fixture = EngineFixture::new(&["durable candidate"], &[], Some(fault)).await;
        assert_eq!(
            fixture.run().await.unwrap(),
            GoalExecutionOutcome::BudgetPaused
        );
        assert_eq!(fixture.task().await.status, TaskStatus::Paused);
        let goal = fixture
            .store
            .get_goal_task(fixture.scope.task_id())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(goal.pause_reason, Some(GoalPauseReason::BudgetExhausted));
        assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
        assert!(goal.pending_call_id.is_none() && goal.pending_call_epoch.is_none());
        let message = "fixture ordinary daily spend refused";
        assert!(goal.pause_description.is_none());
        assert_eq!(goal.blockers.len(), 1);
        assert_eq!(
            goal.blockers[0].kind,
            zeroclaw_goal::GoalBlockerKind::Budget
        );
        assert_eq!(goal.blockers[0].message, message);
        assert!(goal.blockers[0].payload.is_none());
        assert_eq!(fixture.steps().len(), if verifier { 3 } else { 1 });
        assert_eq!(
            fixture.history(),
            if verifier {
                vec![("assistant".into(), "durable candidate".into())]
            } else {
                Vec::new()
            }
        );
        let script = fixture.driver.script.lock().unwrap();
        assert!(script.published_core_errors.is_empty());
        assert!(script.published_notices.is_empty());
    }
}

#[tokio::test]
async fn engine_unqualified_or_superseded_spend_refusal_remains_terminal() {
    for case in [
        SpendRefusalCase::Raw,
        SpendRefusalCase::SameText,
        SpendRefusalCase::NestedNegative,
        SpendRefusalCase::Superseded,
        SpendRefusalCase::TypedAccounting,
    ] {
        for verifier in [false, true] {
            let fault = if verifier {
                ScriptedFault::VerifierSpendRefusal(case)
            } else {
                ScriptedFault::ParentSpendRefusal(case)
            };
            let mut fixture = EngineFixture::new(&["durable candidate"], &[], Some(fault)).await;
            let error = fixture.run().await.unwrap_err();
            assert!(format!("{error:#}").contains("fixture ordinary daily spend refused"));
            assert_eq!(fixture.task().await.status, TaskStatus::Failed, "{case:?}");
            let expected = if matches!(case, SpendRefusalCase::TypedAccounting) {
                "accounting_missing_or_invalid"
            } else if !verifier && matches!(case, SpendRefusalCase::NestedNegative) {
                "parent_checkpoint_failed"
            } else if verifier {
                "verifier_operation_failed"
            } else {
                "parent_operation_failed"
            };
            assert_eq!(fixture.reason().await.as_deref(), Some(expected));
            assert_eq!(fixture.steps().len(), if verifier { 3 } else { 1 });
            let goal = fixture
                .store
                .get_goal_task(fixture.scope.task_id())
                .await
                .unwrap()
                .unwrap();
            assert_ne!(goal.pause_reason, Some(GoalPauseReason::BudgetExhausted));
        }
    }
}

#[tokio::test]
async fn engine_spend_refusal_preserves_durable_accounting_and_pending_precedence() {
    for case in [
        SpendRefusalCase::Durable(GoalAccountingState::Missing),
        SpendRefusalCase::Durable(GoalAccountingState::Invalid),
        SpendRefusalCase::Durable(GoalAccountingState::OutcomeUnknown),
        SpendRefusalCase::Pending,
    ] {
        for verifier in [false, true] {
            let fault = if verifier {
                ScriptedFault::VerifierSpendRefusal(case)
            } else {
                ScriptedFault::ParentSpendRefusal(case)
            };
            let mut fixture = EngineFixture::new(&["durable candidate"], &[], Some(fault)).await;
            let error = fixture.run().await.unwrap_err();
            assert_eq!(
                zeroclaw_api::turn_stop::turn_stop(&error).unwrap().code,
                zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted
            );
            let failure = error.downcast_ref::<GoalAccountingFailure>().unwrap();
            let (state, pending) = match case {
                SpendRefusalCase::Durable(state) => (state, false),
                _ => (GoalAccountingState::Complete, true),
            };
            assert_eq!(failure.accounting_state(), state);
            assert_eq!(failure.has_pending_operation(), pending);
            assert_eq!(fixture.task().await.status, TaskStatus::Failed);
            assert_eq!(
                fixture.reason().await.as_deref(),
                Some(if pending || state == GoalAccountingState::OutcomeUnknown {
                    "accounting_outcome_unknown"
                } else {
                    "accounting_missing_or_invalid"
                })
            );
            assert_eq!(fixture.steps().len(), if verifier { 3 } else { 1 });
        }
    }
}

#[tokio::test]
async fn engine_spend_refusal_requires_pricing_only_for_a_finite_goal_cost_limit() {
    for finite_cost in [false, true] {
        let mut fixture = EngineFixture::new(
            &[],
            &[],
            Some(ScriptedFault::ParentSpendRefusal(SpendRefusalCase::Clean)),
        )
        .await;
        if finite_cost {
            assert_eq!(
                fixture
                    .store
                    .update_session_goal_limits(
                        fixture.scope.task_id(),
                        fixture.scope.session_id(),
                        fixture.scope.execution_epoch(),
                        Some(100),
                        Some(1.0)
                    )
                    .await
                    .unwrap(),
                GoalTransitionResult::Applied
            );
        }
        let costs = fixture._directory.path().join("costs");
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig {
                    enabled: true,
                    ..Default::default()
                },
                &costs,
            )
            .unwrap(),
        );
        let mut usage =
            zeroclaw_config::cost::types::TokenUsage::new("unpriced-model", 5, 2, 0, 0.0, 0.0, 0.0);
        usage.pricing_available = false;
        usage.unpriced_tokens = usage.total_tokens;
        tracker
            .record_usage_with_task_attribution(usage, Some("main"), Some(fixture.scope.task_id()))
            .unwrap();
        assert_eq!(
            tracker
                .get_strict_usage_totals_for_task_with_pricing(fixture.scope.task_id())
                .unwrap(),
            (7, 0.0, false)
        );
        let before = std::fs::read(costs.join("state/costs.jsonl")).unwrap();
        let accounting = Arc::new(
            RuntimeGoalOperationAccountingFactory::new(
                fixture.store.clone(),
                tracker.clone(),
                "main",
                Arc::new(ModelProviderGoalUsagePricer::new(Arc::new(
                    std::collections::HashMap::new(),
                ))),
            )
            .unwrap(),
        );
        let result = fixture.run_with_factory(accounting).await;
        if finite_cost {
            let error = result.unwrap_err();
            assert!(format!("{error:#}").contains("Goal cost budget lacks complete pricing"));
            assert_eq!(
                zeroclaw_api::turn_stop::turn_stop(&error).unwrap().code,
                zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted
            );
            assert_eq!(fixture.task().await.status, TaskStatus::Failed);
            assert_eq!(
                fixture.reason().await.as_deref(),
                Some("pricing_unavailable")
            );
        } else {
            assert_eq!(result.unwrap(), GoalExecutionOutcome::BudgetPaused);
            assert_eq!(fixture.task().await.status, TaskStatus::Paused);
        }
        assert_eq!(
            tracker
                .get_usage_totals_for_task(fixture.scope.task_id())
                .unwrap()
                .0,
            7
        );
        assert_eq!(
            std::fs::read(costs.join("state/costs.jsonl")).unwrap(),
            before
        );
        let goal = fixture
            .store
            .get_goal_task(fixture.scope.task_id())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
        assert!(goal.pending_call_id.is_none() && goal.pending_call_epoch.is_none());
    }
}

#[tokio::test]
async fn engine_spend_refusal_preserves_committed_operator_pause_and_cancel() {
    for case in [SpendRefusalCase::OperatorPause, SpendRefusalCase::Cancel] {
        let mut fixture =
            EngineFixture::new(&[], &[], Some(ScriptedFault::ParentSpendRefusal(case))).await;
        assert_eq!(fixture.run().await.unwrap(), GoalExecutionOutcome::Fenced);
        let task = fixture.task().await;
        let goal = fixture
            .store
            .get_goal_task(fixture.scope.task_id())
            .await
            .unwrap()
            .unwrap();
        if matches!(case, SpendRefusalCase::OperatorPause) {
            assert_eq!(task.status, TaskStatus::Paused);
            assert_eq!(goal.pause_reason, Some(GoalPauseReason::OperatorPaused));
        } else {
            assert_eq!(task.status, TaskStatus::Cancelled);
            assert_eq!(fixture.reason().await.as_deref(), Some("operator_cancel"));
        }
        assert_eq!(fixture.steps().len(), 1);
        assert!(fixture.history().is_empty());
    }
}

#[tokio::test]
async fn engine_stale_spend_pause_cas_cannot_abandon_the_same_running_epoch() {
    let mut fixture = EngineFixture::new(
        &[],
        &[],
        Some(ScriptedFault::ParentSpendRefusal(SpendRefusalCase::Clean)),
    )
    .await;
    let connection =
        rusqlite::Connection::open(fixture._directory.path().join("control/control_plane.db"))
            .unwrap();
    connection.execute_batch("CREATE TRIGGER ignore_spend_pause BEFORE UPDATE OF status ON tasks WHEN NEW.status = 'paused' BEGIN SELECT RAISE(IGNORE); END;").unwrap();
    drop(connection);
    let error = fixture.run().await.unwrap_err();
    assert_eq!(
        zeroclaw_api::turn_stop::turn_stop(&error).unwrap().code,
        zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted
    );
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("lifecycle_persistence_failed")
    );
    assert_eq!(fixture.steps().len(), 1);
}

/// Interpose only the ordinary-budget pause. Every canonical row and guarded
/// write remains in the existing SQLite owner, including the competing winner.
struct SpendPauseRaceRegistry {
    store: Arc<SqliteTaskStore>,
    replacement: bool,
    fail_winner_read: bool,
    winner_read_pending: AtomicBool,
    pause_calls: AtomicUsize,
    old_pause_result: Mutex<Option<GoalTransitionResult>>,
}

#[async_trait]
impl GoalTaskRegistry for SpendPauseRaceRegistry {
    async fn begin_operation_dispatch(
        &self,
        task_id: &str,
        session_id: &str,
        expected_epoch: i64,
        pending_call_id: &str,
    ) -> anyhow::Result<Option<zeroclaw_goal::task::GoalDispatchStart>> {
        self.store
            .begin_operation_dispatch(task_id, session_id, expected_epoch, pending_call_id)
            .await
    }

    async fn record_control_intent(
        &self,
        intent: &zeroclaw_goal::task::GoalControlIntent,
    ) -> anyhow::Result<()> {
        self.store.record_control_intent(intent).await
    }
    async fn claim_control_intent(
        &self,
        id: &str,
        boot: &str,
    ) -> anyhow::Result<GoalTransitionResult> {
        self.store.claim_control_intent(id, boot).await
    }
    async fn settle_control_intent(
        &self,
        id: &str,
        settlement: zeroclaw_goal::task::GoalControlIntentSettlement,
    ) -> anyhow::Result<GoalTransitionResult> {
        self.store.settle_control_intent(id, settlement).await
    }
    async fn latest_active_goal_for_agent(
        &self,
        agent: &str,
    ) -> anyhow::Result<Option<TaskRecord>> {
        self.store.latest_active_goal_for_agent(agent).await
    }
    async fn latest_active_goal_for_context(
        &self,
        agent: &str,
        route: Option<&str>,
        principal: Option<&str>,
    ) -> anyhow::Result<Option<TaskRecord>> {
        self.store
            .latest_active_goal_for_context(agent, route, principal)
            .await
    }
    async fn latest_active_goal_id_for_context(
        &self,
        agent: &str,
        route: Option<&str>,
        principal: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        self.store
            .latest_active_goal_id_for_context(agent, route, principal)
            .await
    }
    async fn get_goal_task(&self, id: &str) -> anyhow::Result<Option<GoalTaskRecord>> {
        self.store.get_goal_task(id).await
    }
    async fn update_goal_limits(
        &self,
        id: &str,
        tokens: Option<u64>,
        cost: Option<f64>,
    ) -> anyhow::Result<()> {
        self.store.update_goal_limits(id, tokens, cost).await
    }
    async fn update_goal_pause(
        &self,
        id: &str,
        pause: Option<GoalPauseState>,
    ) -> anyhow::Result<()> {
        self.store.update_goal_pause(id, pause).await
    }
    async fn set_continuation_context(
        &self,
        id: &str,
        context: Option<TaskContinuationContext>,
    ) -> anyhow::Result<()> {
        self.store.set_continuation_context(id, context).await
    }
    async fn get_continuation_context(
        &self,
        id: &str,
    ) -> anyhow::Result<Option<TaskContinuationContext>> {
        self.store.get_continuation_context(id).await
    }
    async fn current_goal_for_session(&self, session: &str) -> anyhow::Result<Option<TaskRecord>> {
        if self.winner_read_pending.swap(false, Ordering::SeqCst) {
            anyhow::bail!("fixture post-CAS winning-state read failed");
        }
        self.store.current_goal_for_session(session).await
    }
    async fn terminal_reason_for_session_goal(
        &self,
        id: &str,
        session: &str,
    ) -> anyhow::Result<Option<String>> {
        self.store
            .terminal_reason_for_session_goal(id, session)
            .await
    }
    async fn create_or_replace_session_goal(
        &self,
        task: TaskRecord,
        goal: GoalTaskRecord,
    ) -> anyhow::Result<GoalTransitionResult> {
        self.store.create_or_replace_session_goal(task, goal).await
    }
    async fn pause_session_goal(
        &self,
        id: &str,
        session: &str,
        epoch: i64,
        pause: GoalPauseState,
    ) -> anyhow::Result<GoalTransitionResult> {
        if pause.reason != GoalPauseReason::BudgetExhausted {
            return self
                .store
                .pause_session_goal(id, session, epoch, pause)
                .await;
        }
        assert_eq!(self.pause_calls.fetch_add(1, Ordering::SeqCst), 0);
        let mut task = self.store.current_goal_for_session(session).await?.unwrap();
        let mut goal = self.store.get_goal_task(id).await?.unwrap();
        assert_eq!(task.id, id);
        assert_eq!(task.status, TaskStatus::Running);
        assert_eq!(task.execution_epoch, epoch);
        assert_eq!(
            self.store
                .finish_session_goal(
                    id,
                    session,
                    epoch,
                    TaskStatus::Cancelled,
                    Some("fixture competing cancel".into())
                )
                .await?,
            GoalTransitionResult::Applied
        );
        if self.replacement {
            task.id = format!("{id}-replacement");
            task.status = TaskStatus::Running;
            task.execution_epoch = 1;
            task.finished_at = None;
            task.heartbeat_at = None;
            task.started_at = chrono::Utc::now().to_rfc3339();
            goal.task_id = task.id.clone();
            assert_eq!(
                self.store
                    .create_or_replace_session_goal(task, goal)
                    .await?,
                GoalTransitionResult::Applied
            );
        }
        // The winner is committed after the engine's precheck but before its
        // real old-epoch CAS, not substituted for the CAS result itself.
        let result = self
            .store
            .pause_session_goal(id, session, epoch, pause)
            .await?;
        assert!(matches!(
            result,
            GoalTransitionResult::Stale | GoalTransitionResult::Missing
        ));
        *self.old_pause_result.lock().unwrap() = Some(result);
        self.winner_read_pending
            .store(self.fail_winner_read, Ordering::SeqCst);
        Ok(result)
    }
    async fn resume_session_goal(
        &self,
        id: &str,
        session: &str,
        epoch: i64,
        pid: u32,
        boot: &str,
    ) -> anyhow::Result<GoalTransitionResult> {
        self.store
            .resume_session_goal(id, session, epoch, pid, boot)
            .await
    }
    async fn finish_session_goal(
        &self,
        id: &str,
        session: &str,
        epoch: i64,
        status: TaskStatus,
        error: Option<String>,
    ) -> anyhow::Result<GoalTransitionResult> {
        self.store
            .finish_session_goal(id, session, epoch, status, error)
            .await
    }
    async fn admit_pending_operation(
        &self,
        id: &str,
        session: &str,
        epoch: i64,
        operation: &str,
    ) -> anyhow::Result<GoalTransitionResult> {
        self.store
            .admit_pending_operation(id, session, epoch, operation)
            .await
    }
    async fn settle_pending_operation(
        &self,
        id: &str,
        session: &str,
        epoch: i64,
        operation: &str,
        state: GoalAccountingState,
    ) -> anyhow::Result<GoalTransitionResult> {
        self.store
            .settle_pending_operation(id, session, epoch, operation, state)
            .await
    }
    async fn update_session_goal_limits(
        &self,
        id: &str,
        session: &str,
        epoch: i64,
        tokens: Option<u64>,
        cost: Option<f64>,
    ) -> anyhow::Result<GoalTransitionResult> {
        self.store
            .update_session_goal_limits(id, session, epoch, tokens, cost)
            .await
    }
    async fn delete_session_goal(
        &self,
        id: &str,
        session: &str,
        epoch: i64,
    ) -> anyhow::Result<GoalTransitionResult> {
        self.store.delete_session_goal(id, session, epoch).await
    }
}

#[tokio::test]
async fn engine_spend_pause_cas_loses_to_committed_cancel_or_replacement_and_reconciles_exact_winner()
 {
    for replacement in [false, true] {
        for fail_winner_read in [false, true] {
            let mut fixture = EngineFixture::new(
                &[],
                &[],
                Some(ScriptedFault::ParentSpendRefusal(SpendRefusalCase::Clean)),
            )
            .await;
            let registry = Arc::new(SpendPauseRaceRegistry {
                store: Arc::clone(&fixture.store),
                replacement,
                fail_winner_read,
                winner_read_pending: AtomicBool::new(false),
                pause_calls: AtomicUsize::new(0),
                old_pause_result: Mutex::new(None),
            });
            fixture.runtime = GoalRuntime::new(registry.clone());
            let result = fixture.run().await;
            if fail_winner_read {
                let error = result.unwrap_err();
                assert_eq!(
                    zeroclaw_api::turn_stop::turn_stop(&error).unwrap().code,
                    zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted
                );
                let text = format!("{error:#}");
                assert!(text.contains("fixture post-CAS winning-state read failed"));
                assert_eq!(
                    text.matches("fixture ordinary daily spend refused").count(),
                    1
                );
            } else {
                assert_eq!(result.unwrap(), GoalExecutionOutcome::Fenced);
            }
            assert_eq!(registry.pause_calls.load(Ordering::SeqCst), 1);
            assert!(matches!(
                *registry.old_pause_result.lock().unwrap(),
                Some(GoalTransitionResult::Stale | GoalTransitionResult::Missing)
            ));
            let winner = fixture.task().await;
            if replacement {
                assert_eq!(
                    winner.id,
                    format!("{}-replacement", fixture.scope.task_id())
                );
                assert_eq!(winner.status, TaskStatus::Running);
                assert_eq!(winner.execution_epoch, 1);
                let goal = fixture
                    .store
                    .get_goal_task(&winner.id)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(goal.pause_reason.is_none());
                assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
            } else {
                assert_eq!(winner.id, fixture.scope.task_id());
                assert_eq!(winner.status, TaskStatus::Cancelled);
                assert_eq!(
                    fixture.reason().await.as_deref(),
                    Some("fixture competing cancel")
                );
            }
            assert_eq!(fixture.steps().len(), 1);
            assert!(fixture.history().is_empty());
            assert!(
                fixture
                    .driver
                    .script
                    .lock()
                    .unwrap()
                    .published_core_errors
                    .is_empty()
            );
        }
    }
}

#[tokio::test]
async fn engine_spend_pause_sql_and_completeness_read_errors_retain_the_native_refusal() {
    for bad_read in [false, true] {
        let case = if bad_read {
            SpendRefusalCase::BadAccountingRead
        } else {
            SpendRefusalCase::Clean
        };
        let mut fixture =
            EngineFixture::new(&[], &[], Some(ScriptedFault::ParentSpendRefusal(case))).await;
        if !bad_read {
            let connection = rusqlite::Connection::open(
                fixture._directory.path().join("control/control_plane.db"),
            )
            .unwrap();
            connection.execute_batch("CREATE TRIGGER fail_spend_pause BEFORE UPDATE OF status ON tasks WHEN NEW.status = 'paused' BEGIN SELECT RAISE(FAIL, 'fixture spend pause SQL failure'); END;").unwrap();
        }
        let error = fixture.run().await.unwrap_err();
        assert_eq!(
            zeroclaw_api::turn_stop::turn_stop(&error).unwrap().code,
            zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted
        );
        let text = format!("{error:#}");
        assert!(
            text.contains(if bad_read {
                "get goal task"
            } else {
                "fixture spend pause SQL failure"
            }),
            "{text}"
        );
        assert_eq!(
            text.matches("fixture ordinary daily spend refused").count(),
            1,
            "{text}"
        );
        // Neither failure may claim that the Goal has paused.
        assert_eq!(fixture.task().await.status, TaskStatus::Failed);
        assert_eq!(
            fixture.reason().await.as_deref(),
            Some(if bad_read {
                "accounting_missing_or_invalid"
            } else {
                "lifecycle_persistence_failed"
            })
        );
        assert_eq!(fixture.steps().len(), 1);
    }
}

#[tokio::test]
async fn engine_incomplete_accounting_names_the_durable_condition() {
    // A successful parent over durable Invalid accounting cannot append or verify.
    let mut fixture =
        EngineFixture::new(&["candidate"], &[], Some(ScriptedFault::SettleIncomplete)).await;
    let error = fixture.run().await.unwrap_err();
    assert!(error.to_string().contains("Goal accounting is incomplete"));
    assert!(error.to_string().contains("invalid or could not be priced"));
    assert!(error.downcast_ref::<GoalAccountingFailure>().is_some());
    assert_eq!(fixture.steps(), vec![ScriptedStep::Parent(Vec::new())]);
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_missing_or_invalid")
    );
}

#[tokio::test]
async fn engine_empty_candidate_over_incomplete_accounting_fails_as_accounting() {
    // Accounting failure takes precedence over an empty parent response.
    let mut fixture =
        EngineFixture::new(&["   "], &[], Some(ScriptedFault::SettleIncomplete)).await;
    let error = fixture.run().await.unwrap_err();
    assert!(error.downcast_ref::<GoalAccountingFailure>().is_some());
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_missing_or_invalid")
    );
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(fixture.steps(), vec![ScriptedStep::Parent(Vec::new())]);
    assert!(fixture.history().is_empty());
}

#[tokio::test]
async fn engine_empty_candidate_fails_without_append_or_verifier() {
    // Complete accounting does not make an empty response a candidate.
    let mut fixture = EngineFixture::new(&["   "], &[], None).await;
    let error = fixture.run().await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Goal parent returned an empty candidate")
    );
    assert_eq!(fixture.reason().await.as_deref(), Some("candidate_empty"));
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(fixture.steps(), vec![ScriptedStep::Parent(Vec::new())]);
    assert!(fixture.history().is_empty());
}

#[tokio::test]
async fn engine_torn_ledger_after_settlement_is_an_accounting_failure() {
    let mut fixture = EngineFixture::new(
        &["candidate"],
        &[],
        Some(ScriptedFault::CorruptLedgerAfterParent),
    )
    .await;
    assert_eq!(
        fixture
            .store
            .update_session_goal_limits(
                fixture.scope.task_id(),
                fixture.scope.session_id(),
                fixture.scope.execution_epoch(),
                Some(100),
                Some(1.0),
            )
            .await
            .unwrap(),
        GoalTransitionResult::Applied
    );
    let tracker = Arc::new(
        zeroclaw_config::cost::CostTracker::new(
            zeroclaw_config::schema::CostConfig::default(),
            fixture._directory.path(),
        )
        .unwrap(),
    );
    let rates = std::collections::HashMap::from([
        ("model.input".to_owned(), 1.0),
        ("model.output".to_owned(), 2.0),
    ]);
    let pricer = Arc::new(
        zeroclaw_runtime::goal_accounting::ModelProviderGoalUsagePricer::new(Arc::new(
            std::collections::HashMap::from([("primary".to_owned(), rates)]),
        )),
    );
    let factory = Arc::new(
        zeroclaw_runtime::goal_accounting::RuntimeGoalOperationAccountingFactory::new(
            fixture.store.clone() as Arc<dyn GoalTaskRegistry>,
            tracker,
            "main",
            pricer,
        )
        .unwrap(),
    );
    let error = fixture.run_with_factory(factory).await.unwrap_err();
    assert!(error.downcast_ref::<GoalAccountingFailure>().is_some());
    assert!(
        error
            .to_string()
            .contains("failed to read Goal accounting after an operation")
    );
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_missing_or_invalid")
    );
    assert_eq!(fixture.steps(), vec![ScriptedStep::Parent(Vec::new())]);
    let ledger = std::fs::read_to_string(&fixture.driver.ledger_file).unwrap();
    let mut lines = ledger.lines();
    let record: zeroclaw_config::cost::types::CostRecord =
        serde_json::from_str(lines.next().unwrap()).unwrap();
    assert_eq!(record.usage.total_tokens, 12);
    assert_eq!(record.task_id.as_deref(), Some(fixture.scope.task_id()));
    assert_eq!(lines.next(), Some("{\"partial\":"));
    assert_eq!(lines.next(), None);
}

async fn assert_pricing_read_failure_settles_epoch(fail_on_call: usize) {
    let mut fixture = EngineFixture::new(&["answer"], &[SCRIPTED_COMPLETE], None).await;
    assert_eq!(
        fixture
            .store
            .update_session_goal_limits(
                fixture.scope.task_id(),
                fixture.scope.session_id(),
                fixture.scope.execution_epoch(),
                Some(100),
                Some(1.0),
            )
            .await
            .unwrap(),
        GoalTransitionResult::Applied
    );
    let factory = Arc::new(FailingPricingFactory {
        fail_on_call,
        pause_before_failure: None,
    });
    let error = fixture.run_with_factory(factory).await.unwrap_err();
    let rendered = format!("{error:#}");
    assert!(rendered.contains("failed to check pricing for actual Goal provider usage"));
    assert_eq!(
        rendered
            .matches("fixture pricing ledger read failed")
            .count(),
        1
    );
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("pricing_unavailable")
    );
    let steps = fixture.steps();
    if fail_on_call == 1 {
        assert_eq!(steps, vec![ScriptedStep::Parent(Vec::new())]);
    } else {
        assert!(matches!(steps.last(), Some(ScriptedStep::Verifier(_))));
        assert_eq!(
            fixture.history(),
            vec![("assistant".into(), "answer".into())]
        );
    }
}

#[tokio::test]
async fn engine_parent_pricing_read_failure_settles_epoch() {
    assert_pricing_read_failure_settles_epoch(1).await;
}

#[tokio::test]
async fn engine_verifier_pricing_read_failure_settles_epoch() {
    assert_pricing_read_failure_settles_epoch(2).await;
}

#[tokio::test]
async fn engine_pricing_read_failure_preserves_winning_pause() {
    let mut fixture = EngineFixture::new(&["answer"], &[], None).await;
    assert_eq!(
        fixture
            .store
            .update_session_goal_limits(
                fixture.scope.task_id(),
                fixture.scope.session_id(),
                fixture.scope.execution_epoch(),
                Some(100),
                Some(1.0),
            )
            .await
            .unwrap(),
        GoalTransitionResult::Applied
    );
    let factory = Arc::new(FailingPricingFactory {
        fail_on_call: 1,
        pause_before_failure: Some(Arc::clone(&fixture.store)),
    });
    let error = fixture.run_with_factory(factory).await.unwrap_err();
    let rendered = format!("{error:#}");
    assert!(rendered.contains("fixture pricing ledger read failed"));
    assert!(rendered.contains("Goal failure lost its execution fence"));
    assert_eq!(
        rendered
            .matches("fixture pricing ledger read failed")
            .count(),
        1
    );
    assert_eq!(fixture.task().await.status, TaskStatus::Paused);
}

async fn assert_goal_record_read_failure_settles_epoch(fault: ScriptedFault) {
    let mut fixture = EngineFixture::new(&["answer"], &[SCRIPTED_COMPLETE], Some(fault)).await;
    let error = fixture.run().await.unwrap_err();
    let rendered = format!("{error:#}");
    assert!(rendered.contains("failed to read Goal accounting after an operation"));
    assert!(rendered.contains("get goal task"));
    assert!(error.to_string().contains("get goal task"));
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_missing_or_invalid")
    );
}

#[tokio::test]
async fn engine_parent_goal_record_read_failure_settles_epoch() {
    assert_goal_record_read_failure_settles_epoch(ScriptedFault::CorruptGoalAfterParent).await;
}

#[tokio::test]
async fn engine_verifier_goal_record_read_failure_settles_epoch() {
    assert_goal_record_read_failure_settles_epoch(ScriptedFault::CorruptGoalAfterVerifier).await;
}

#[tokio::test]
async fn engine_goal_record_read_failure_preserves_later_pause_and_marker() {
    let mut fixture = EngineFixture::new(
        &["answer"],
        &[],
        Some(ScriptedFault::PauseThenCorruptGoalAfterParent),
    )
    .await;
    let error = fixture.run().await.unwrap_err();
    assert!(format!("{error:#}").contains("Goal failure lost its execution fence"));
    let task = fixture.task().await;
    assert_eq!(task.status, TaskStatus::Paused);
    assert_eq!(task.execution_epoch, fixture.scope.execution_epoch() + 1);
    let connection = rusqlite::Connection::open(&fixture.driver.control_db).unwrap();
    let marker: (Option<String>, Option<i64>) = connection
        .query_row(
            "SELECT pending_tool_batch_id, pending_tool_epoch FROM goal_tasks WHERE task_id = ?1",
            [fixture.scope.task_id()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        marker,
        (
            Some("fixture-batch".into()),
            Some(fixture.scope.execution_epoch())
        )
    );
}

#[tokio::test]
async fn engine_parent_unknown_outcome_preserves_error_and_accounting_reason() {
    let mut fixture = EngineFixture::new(&[], &[], Some(ScriptedFault::ParentOutcomeUnknown)).await;
    let error = fixture.run().await.unwrap_err();
    let rendered = format!("{error:#}");
    assert!(rendered.contains("fixture parent interrupted"));
    assert!(rendered.contains("outcome of an earlier Goal model call is unknown"));
    assert_eq!(rendered.matches("fixture parent interrupted").count(), 1);
    assert!(
        error
            .to_string()
            .contains("outcome of an earlier Goal model call is unknown")
    );
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_outcome_unknown")
    );
}

#[tokio::test]
async fn engine_fails_after_fallback_candidate_with_unknown_attempt_accounting() {
    let mut fixture = EngineFixture::new(
        &["fallback candidate"],
        &[SCRIPTED_COMPLETE],
        Some(ScriptedFault::ParentFallbackOutcomeUnknown),
    )
    .await;
    let (tracker, factory) = real_goal_accounting(&fixture);
    let result = fixture.run_with_factory(factory).await;
    assert!(result.is_err());
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_outcome_unknown")
    );
    assert!(
        !fixture
            .steps()
            .iter()
            .any(|step| matches!(step, ScriptedStep::Verifier(_)))
    );
    assert_eq!(
        tracker
            .get_strict_usage_totals_for_task_with_pricing(fixture.scope.task_id())
            .unwrap()
            .0,
        30
    );
    assert_eq!(
        std::fs::read_to_string(&fixture.driver.ledger_file)
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[tokio::test]
async fn engine_verifier_unknown_outcome_preserves_error_and_accounting_reason() {
    let mut fixture = EngineFixture::new(
        &["answer"],
        &[],
        Some(ScriptedFault::VerifierOutcomeUnknown),
    )
    .await;
    let error = fixture.run().await.unwrap_err();
    let rendered = format!("{error:#}");
    assert!(rendered.contains("fixture verifier interrupted"));
    assert!(rendered.contains("outcome of an earlier Goal model call is unknown"));
    assert_eq!(rendered.matches("fixture verifier interrupted").count(), 1);
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_outcome_unknown")
    );
    assert_eq!(
        fixture.history(),
        vec![("assistant".into(), "answer".into())]
    );
}

#[tokio::test]
async fn engine_unknown_outcome_fails_a_pause_that_cannot_resume() {
    let mut fixture = EngineFixture::new(
        &[],
        &[],
        Some(ScriptedFault::PauseAfterParentOutcomeUnknown),
    )
    .await;
    let error = fixture.run().await.unwrap_err();
    let rendered = format!("{error:#}");
    assert!(rendered.contains("fixture parent interrupted"));
    assert!(rendered.contains("outcome of an earlier Goal model call is unknown"));
    assert!(!rendered.contains("Goal failure lost its execution fence"));
    assert_eq!(rendered.matches("fixture parent interrupted").count(), 1);
    assert!(error.downcast_ref::<GoalAccountingFailure>().is_some());
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_outcome_unknown")
    );
}

#[tokio::test]
async fn engine_unknown_outcome_after_pause_is_terminal() {
    let mut fixture = EngineFixture::new(
        &[],
        &[],
        Some(ScriptedFault::PauseBeforeParentOutcomeUnknown),
    )
    .await;
    let error = fixture.run().await.unwrap_err();
    assert!(format!("{error:#}").contains("outcome of an earlier Goal model call is unknown"));
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_outcome_unknown")
    );
}

#[tokio::test]
async fn engine_failed_release_is_not_a_resumable_budget_pause() {
    let mut fixture =
        EngineFixture::new(&[], &[], Some(ScriptedFault::ParentBudgetReleaseFailed)).await;
    let result = fixture.run().await;
    assert!(
        result.is_err(),
        "a release error must not become a resumable pause"
    );
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_outcome_unknown")
    );
}

#[tokio::test]
async fn engine_nested_goal_budget_refusal_does_not_pause_inside_tool() {
    let mut fixture =
        EngineFixture::new(&[], &[], Some(ScriptedFault::RealOwnBudgetNestedTool)).await;
    fixture
        .driver
        .sessions
        .append(
            fixture.scope.session_id(),
            &ChatMessage::user("perform fixture work"),
        )
        .unwrap();
    assert_eq!(
        fixture
            .store
            .update_session_goal_limits(
                fixture.scope.task_id(),
                fixture.scope.session_id(),
                fixture.scope.execution_epoch(),
                Some(20),
                None,
            )
            .await
            .unwrap(),
        GoalTransitionResult::Applied
    );
    let (_tracker, factory) = real_goal_accounting(&fixture);
    let _result = fixture.run_with_factory(factory).await;
    let script = fixture.driver.script.lock().unwrap();
    assert_eq!(script.provider_requests.len(), 2);
    assert_eq!(script.nested_task_status, Some(TaskStatus::Running));
}

#[tokio::test]
async fn engine_real_tool_checkpoint_rejects_invalid_or_uncertain_history() {
    for fault in [
        ReplayFault::Missing,
        ReplayFault::Duplicate,
        ReplayFault::Stray,
        ReplayFault::Reordered,
        ReplayFault::SaveFail,
        ReplayFault::SaveUnknown,
    ] {
        let mut fixture = EngineFixture::new(
            &[],
            &[],
            Some(ScriptedFault::RealOwnBudgetBadHistory(fault)),
        )
        .await;
        fixture
            .driver
            .sessions
            .append(
                fixture.scope.session_id(),
                &ChatMessage::user("perform fixture work"),
            )
            .unwrap();
        assert_eq!(
            fixture
                .store
                .update_session_goal_limits(
                    fixture.scope.task_id(),
                    fixture.scope.session_id(),
                    fixture.scope.execution_epoch(),
                    Some(20),
                    None,
                )
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        let (_tracker, factory) = real_goal_accounting(&fixture);
        let error = fixture.run_with_factory(factory).await.unwrap_err();
        let rendered = format!("{error:#}");
        assert!(rendered.contains("Goal budget is exhausted"));
        assert!(!rendered.contains("PRIVATE_FIXTURE"));
        assert_eq!(fixture.task().await.status, TaskStatus::Failed);
        assert_eq!(
            fixture.reason().await.as_deref(),
            Some("parent_checkpoint_failed")
        );
    }
}

async fn assert_real_tool_turn_checkpoints_before_goal_budget_pause(fault: ScriptedFault) {
    let mut fixture = EngineFixture::new(&[], &[SCRIPTED_COMPLETE], Some(fault)).await;
    fixture
        .driver
        .sessions
        .append(
            fixture.scope.session_id(),
            &ChatMessage::user("perform fixture work"),
        )
        .unwrap();
    assert_eq!(
        fixture
            .store
            .update_session_goal_limits(
                fixture.scope.task_id(),
                fixture.scope.session_id(),
                fixture.scope.execution_epoch(),
                Some(20),
                None,
            )
            .await
            .unwrap(),
        GoalTransitionResult::Applied
    );
    let (tracker, factory) = real_goal_accounting(&fixture);
    let result = fixture.run_with_factory(factory.clone()).await;
    {
        let script = fixture.driver.script.lock().unwrap();
        assert_eq!(script.provider_requests.len(), 2);
        if matches!(fault, ScriptedFault::RealOwnBudgetTreeSummary) {
            assert_eq!(script.tree_remaining, [0]);
        }
        assert!((1..=2).contains(&script.tool_executions));
        assert_eq!(
            script
                .tool_names
                .iter()
                .filter(|name| *name == "fixture_tool")
                .count(),
            1
        );
        assert!(
            script
                .tool_names
                .iter()
                .filter(|name| *name == "session_prompt_list")
                .count()
                <= 1
        );
    }
    let outcome = result.unwrap();
    assert!(matches!(
        outcome,
        zeroclaw_goal::GoalExecutionOutcome::BudgetPaused
    ));
    assert!(
        fixture
            .steps()
            .contains(&ScriptedStep::Checkpoint(TaskStatus::Running))
    );
    assert_eq!(fixture.task().await.status, TaskStatus::Paused);
    assert_eq!(
        tracker
            .get_strict_usage_totals_for_task_with_pricing(fixture.scope.task_id())
            .unwrap()
            .0,
        24
    );
    {
        let script = fixture.driver.script.lock().unwrap();
        assert_eq!(script.provider_requests.len(), 2);
        assert!((1..=2).contains(&script.tool_executions));
    }
    let history = fixture.history();
    assert!(
        history
            .iter()
            .all(|(_, body)| !body.contains("PRIVATE_FIXTURE") && !body.contains("private-call-1"))
    );
    assert!(
        history
            .iter()
            .any(|(role, body)| role == "assistant" && body.contains("fixture-call-1"))
    );
    assert!(
        history
            .iter()
            .any(|(role, body)| role == "tool" && body.contains("fixture-call-1"))
    );
    for raise in [false, true] {
        if raise {
            assert_eq!(
                fixture
                    .store
                    .update_session_goal_limits(
                        fixture.scope.task_id(),
                        fixture.scope.session_id(),
                        fixture.task().await.execution_epoch,
                        Some(100),
                        None,
                    )
                    .await
                    .unwrap(),
                GoalTransitionResult::Applied
            );
        }
        let (_, request) = fixture
            .runtime
            .submit(
                &host_settings(&fixture.config),
                matrix_ingress(),
                fixture.driver.clone(),
                GoalCommand::Resume { response: None },
            )
            .await
            .unwrap()
            .into_parts();
        let request = request.unwrap();
        fixture.scope = request.scope().clone();
        fixture.request = Some(request);
        fixture.run_with_factory(factory.clone()).await.unwrap();
        if !raise {
            assert_eq!(fixture.task().await.status, TaskStatus::Paused);
            assert_eq!(
                fixture
                    .driver
                    .script
                    .lock()
                    .unwrap()
                    .provider_requests
                    .len(),
                2
            );
        }
    }
    {
        let script = fixture.driver.script.lock().unwrap();
        assert_eq!(script.provider_requests.len(), 3);
        assert!((1..=2).contains(&script.tool_executions));
        assert_eq!(
            script
                .tool_names
                .iter()
                .filter(|name| *name == "fixture_tool")
                .count(),
            1
        );
        assert!(
            script
                .tool_names
                .iter()
                .filter(|name| *name == "session_prompt_list")
                .count()
                <= 1
        );
        let replay = &script.provider_requests[2];
        assert!(
            replay
                .iter()
                .all(|message| !message.content.contains("PRIVATE_FIXTURE")
                    && !message.content.contains("private-call-1"))
        );
        let calls = replay
            .iter()
            .filter(|message| {
                message.role == "assistant" && message.content.contains("fixture-call-1")
            })
            .count();
        let results = replay
            .iter()
            .filter(|message| message.role == "tool" && message.content.contains("fixture-call-1"))
            .count();
        assert_eq!((calls, results), (1, 1));
    }
    assert_eq!(fixture.task().await.status, TaskStatus::Completed);
}

#[tokio::test]
async fn engine_real_tool_turn_checkpoints_before_goal_budget_pause() {
    assert_real_tool_turn_checkpoints_before_goal_budget_pause(
        ScriptedFault::RealOwnBudgetToolTurn,
    )
    .await;
}

async fn assert_engine_compaction(fault: SummaryAccountingFault, trim: bool) {
    use SummaryAccountingFault::{
        LedgerUnreadable, ReleaseReportsFailure, SettlementReportsFailure,
    };
    for ingress in [matrix_ingress(), zerocode_ingress("main")] {
        let mut fixture = EngineFixture::with_ingress(
            &[],
            &[SCRIPTED_COMPLETE],
            Some(ScriptedFault::RealCompaction { trim }),
            ingress,
        )
        .await;
        let limit = if trim { 200_000 } else { 100 };
        if trim {
            assert_eq!(
                fixture
                    .store
                    .update_session_goal_limits(
                        fixture.scope.task_id(),
                        fixture.scope.session_id(),
                        fixture.scope.execution_epoch(),
                        Some(limit),
                        None,
                    )
                    .await
                    .unwrap(),
                GoalTransitionResult::Applied
            );
        }
        for row in [
            ChatMessage::user("earlier question"),
            ChatMessage::assistant("earlier answer"),
            ChatMessage::user("current question"),
        ] {
            fixture
                .driver
                .sessions
                .append(fixture.scope.session_id(), &row)
                .unwrap();
        }
        let before = fixture.history();
        let (tracker, inner) = real_goal_accounting(&fixture);
        let probe = SummaryAccountingProbe::new(&fixture, COMPACTION_OPERATION, fault);
        let result = fixture
            .run_with_factory(Arc::new(SummaryFaultFactory {
                inner,
                probe: Arc::clone(&probe),
            }))
            .await;

        let requests = match fault {
            LedgerUnreadable | ReleaseReportsFailure => 3,
            SettlementReportsFailure | SummaryAccountingFault::None => 4,
        };
        assert_eq!(
            fixture
                .driver
                .script
                .lock()
                .unwrap()
                .provider_requests
                .len(),
            requests
        );
        let goal = fixture
            .store
            .get_goal_task(fixture.scope.task_id())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
        assert!(goal.pending_call_id.is_none() && goal.pending_call_epoch.is_none());
        assert_eq!(goal.effective_token_limit, Some(limit));
        let steps = fixture.steps();
        if matches!(fault, SummaryAccountingFault::None) {
            assert_eq!(
                result.unwrap(),
                zeroclaw_goal::GoalExecutionOutcome::Completed
            );
            assert_eq!(
                steps,
                [
                    ScriptedStep::Parent(before.clone()),
                    ScriptedStep::Append(
                        "done".into(),
                        TaskStatus::Running,
                        fixture.scope.execution_epoch()
                    ),
                    ScriptedStep::Verifier("done".into()),
                ]
            );
            let mut expected = before;
            expected.push(("assistant".into(), "done".into()));
            assert_eq!(fixture.history(), expected);
        } else {
            assert_eq!(
                fixture.task().await.status,
                TaskStatus::Failed,
                "{fault:?} {steps:?}"
            );
            assert_eq!(
                fixture.reason().await.as_deref(),
                Some(fault.terminal_reason())
            );
            let error = result.unwrap_err();
            assert!(
                error
                    .chain()
                    .any(|cause| cause.is::<GoalAccountingFailure>())
            );
            let detail = match fault {
                LedgerUnreadable => probe.read_detail.lock().unwrap().clone().unwrap(),
                ReleaseReportsFailure => SUMMARY_RELEASE_DETAIL.into(),
                SettlementReportsFailure => SETTLEMENT_DETAIL.into(),
                SummaryAccountingFault::None => unreachable!(),
            };
            fault.assert_diagnostic(&error, &detail, false);
            assert_eq!(fixture.history(), before);
            assert_eq!(steps, [ScriptedStep::Parent(before)]);
        }
        let verified = usize::from(matches!(fault, SummaryAccountingFault::None));
        assert_eq!(probe.admissions.load(Ordering::SeqCst), 4 + verified);
        assert_eq!(
            probe.dispatches.load(Ordering::SeqCst),
            if matches!(fault, LedgerUnreadable) {
                3
            } else {
                4
            }
        );
        assert_eq!(
            probe.releases.load(Ordering::SeqCst),
            usize::from(matches!(fault, ReleaseReportsFailure))
        );
        assert_eq!(
            probe.settlements.load(Ordering::SeqCst),
            requests + verified
        );
        assert_eq!(
            tracker
                .get_strict_usage_totals_for_task_with_pricing(fixture.scope.task_id())
                .unwrap()
                .0,
            (requests * 12 + verified * 2) as u64 + if trim { TRIM_INPUT - 10 } else { 0 }
        );
    }
}

#[tokio::test]
async fn engine_compaction_verifies_only_the_parent_answer() {
    assert_engine_compaction(SummaryAccountingFault::None, false).await;
}

#[tokio::test]
async fn engine_compaction_failed_release_survives_clean_marker() {
    assert_engine_compaction(SummaryAccountingFault::ReleaseReportsFailure, false).await;
}

#[tokio::test]
async fn engine_compaction_read_failure_survives_recovered_ledger() {
    assert_engine_compaction(SummaryAccountingFault::LedgerUnreadable, false).await;
}

#[tokio::test]
async fn engine_compaction_failed_settlement_survives_clean_marker() {
    assert_engine_compaction(SummaryAccountingFault::SettlementReportsFailure, false).await;
}

#[tokio::test]
async fn engine_compaction_failure_still_enforces_reported_budget() {
    assert_engine_compaction(SummaryAccountingFault::SettlementReportsFailure, true).await;
}

#[tokio::test]
async fn engine_summary_accounting_failure_is_terminal_without_checkpoint() {
    for summary in [
        ScriptedFault::RealOwnBudgetSummary,
        ScriptedFault::RealOwnBudgetTreeSummary,
    ] {
        for fault in [
            SummaryAccountingFault::ReleaseReportsFailure,
            SummaryAccountingFault::LedgerUnreadable,
        ] {
            let mut fixture = EngineFixture::new(&[], &[], Some(summary)).await;
            fixture
                .driver
                .sessions
                .append(
                    fixture.scope.session_id(),
                    &ChatMessage::user("perform fixture work"),
                )
                .unwrap();
            let (tracker, inner) = real_goal_accounting(&fixture);
            let probe = SummaryAccountingProbe::new(&fixture, SUMMARY_OPERATION, fault);
            let result = fixture
                .run_with_factory(Arc::new(SummaryFaultFactory {
                    inner,
                    probe: Arc::clone(&probe),
                }))
                .await;

            assert_eq!(fixture.task().await.status, TaskStatus::Failed, "{fault:?}");
            assert_eq!(
                fixture.reason().await.as_deref(),
                Some(fault.terminal_reason()),
                "{fault:?}"
            );
            let error = result.unwrap_err();
            assert!(
                error
                    .chain()
                    .any(|cause| cause.is::<GoalAccountingFailure>())
            );
            assert_eq!(probe.admissions.load(Ordering::SeqCst), SUMMARY_OPERATION);
            let totals =
                tracker.get_strict_usage_totals_for_task_with_pricing(fixture.scope.task_id());
            let (detail, releases) = match fault {
                SummaryAccountingFault::None | SummaryAccountingFault::SettlementReportsFailure => {
                    unreachable!()
                }
                SummaryAccountingFault::ReleaseReportsFailure => {
                    assert_eq!(totals.unwrap().0, 24);
                    (SUMMARY_RELEASE_DETAIL.to_owned(), 1)
                }
                SummaryAccountingFault::LedgerUnreadable => {
                    (format!("{:#}", totals.unwrap_err()), 0)
                }
            };
            fault.assert_diagnostic(&error, &detail, true);
            assert_eq!(probe.releases.load(Ordering::SeqCst), releases);
            assert_eq!(
                fixture
                    .driver
                    .script
                    .lock()
                    .unwrap()
                    .provider_requests
                    .len(),
                2
            );
            assert!(
                !fixture
                    .steps()
                    .iter()
                    .any(|step| matches!(step, ScriptedStep::Checkpoint(_)))
            );
            assert_eq!(
                fixture.history(),
                [("user".to_owned(), "perform fixture work".to_owned())]
            );
        }
    }
}

#[tokio::test]
async fn engine_summary_refusal_checkpoints_before_goal_budget_pause() {
    assert_real_tool_turn_checkpoints_before_goal_budget_pause(ScriptedFault::RealOwnBudgetSummary)
        .await;
}

#[tokio::test]
async fn engine_tree_summary_refusal_checkpoints_before_goal_budget_pause() {
    assert_real_tool_turn_checkpoints_before_goal_budget_pause(
        ScriptedFault::RealOwnBudgetTreeSummary,
    )
    .await;
}

#[tokio::test]
async fn engine_summary_ordinary_limit_preserves_pause_cause_and_tool_history() {
    use zeroclaw_runtime::agent::cost::{
        TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext,
    };

    let mut fixture = EngineFixture::new(
        &[],
        &[SCRIPTED_COMPLETE],
        Some(ScriptedFault::RealOwnBudgetSummary),
    )
    .await;
    fixture
        .driver
        .sessions
        .append(
            fixture.scope.session_id(),
            &ChatMessage::user("perform fixture work"),
        )
        .unwrap();
    assert_eq!(
        fixture
            .store
            .update_session_goal_limits(
                fixture.scope.task_id(),
                fixture.scope.session_id(),
                fixture.scope.execution_epoch(),
                Some(100),
                None,
            )
            .await
            .unwrap(),
        GoalTransitionResult::Applied
    );
    let tracker = Arc::new(
        zeroclaw_config::cost::CostTracker::new(
            zeroclaw_config::schema::CostConfig {
                enabled: true,
                daily_limit_usd: 2.0,
                monthly_limit_usd: 100.0,
                ..Default::default()
            },
            fixture._directory.path(),
        )
        .unwrap(),
    );
    let rates = std::collections::HashMap::from([
        ("model.input".to_owned(), 100_000.0),
        ("model.output".to_owned(), 100_000.0),
    ]);
    let pricing = Arc::new(std::collections::HashMap::from([(
        "fallback".to_owned(),
        rates,
    )]));
    let factory = Arc::new(
        zeroclaw_runtime::goal_accounting::RuntimeGoalOperationAccountingFactory::new(
            fixture.store.clone() as Arc<dyn GoalTaskRegistry>,
            Arc::clone(&tracker),
            "main",
            Arc::new(
                zeroclaw_runtime::goal_accounting::ModelProviderGoalUsagePricer::new(Arc::clone(
                    &pricing,
                )),
            ),
        )
        .unwrap(),
    );
    let context = ToolLoopCostTrackingContext::new(Arc::clone(&tracker), pricing);
    let outcome = TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(context.clone()),
            fixture.run_with_factory(factory.clone()),
        )
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        zeroclaw_goal::GoalExecutionOutcome::BudgetPaused
    ));
    assert_eq!(fixture.task().await.status, TaskStatus::Paused);
    assert!(
        fixture
            .steps()
            .contains(&ScriptedStep::Checkpoint(TaskStatus::Running))
    );
    let goal = fixture
        .store
        .get_goal_task(fixture.scope.task_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(goal.pause_reason, Some(GoalPauseReason::BudgetExhausted));
    assert!(goal.blockers.iter().any(|blocker| {
        blocker.message.contains("Budget exceeded") && blocker.message.contains("2.00")
    }));
    assert!(
        fixture
            .history()
            .iter()
            .any(|(role, body)| { role == "tool" && body.contains("fixture-call-1") })
    );
    assert_eq!(
        fixture
            .driver
            .script
            .lock()
            .unwrap()
            .provider_requests
            .len(),
        2
    );

    for raise in [false, true] {
        if raise {
            let mut config = tracker.config();
            config.daily_limit_usd = 10.0;
            tracker.update_config(config);
        }
        let (_, request) = fixture
            .runtime
            .submit(
                &host_settings(&fixture.config),
                matrix_ingress(),
                fixture.driver.clone(),
                GoalCommand::Resume { response: None },
            )
            .await
            .unwrap()
            .into_parts();
        let request = request.unwrap();
        fixture.scope = request.scope().clone();
        fixture.request = Some(request);
        TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(
                Some(context.clone()),
                fixture.run_with_factory(factory.clone()),
            )
            .await
            .unwrap();
        if !raise {
            assert_eq!(fixture.task().await.status, TaskStatus::Paused);
            assert_eq!(
                fixture
                    .driver
                    .script
                    .lock()
                    .unwrap()
                    .provider_requests
                    .len(),
                2
            );
        }
    }
    assert_eq!(
        fixture
            .steps()
            .iter()
            .filter(|step| matches!(step, ScriptedStep::Checkpoint(_)))
            .count(),
        1,
        "a resume refused before tools must not repeat the durable checkpoint"
    );
    assert_eq!(fixture.task().await.status, TaskStatus::Completed);
    assert_eq!(
        fixture
            .driver
            .script
            .lock()
            .unwrap()
            .provider_requests
            .len(),
        3
    );
}

#[tokio::test]
async fn engine_own_budget_verifier_refusal_keeps_candidate() {
    let mut fixture =
        EngineFixture::new(&["answer"], &[], Some(ScriptedFault::VerifierOwnBudget)).await;
    let (_tracker, factory) = real_goal_accounting(&fixture);
    let outcome = fixture.run_with_factory(factory).await.unwrap();
    assert!(matches!(
        outcome,
        zeroclaw_goal::GoalExecutionOutcome::BudgetPaused
    ));
    assert_eq!(fixture.task().await.status, TaskStatus::Paused);
    assert_eq!(
        fixture.history(),
        vec![("assistant".into(), "answer".into())]
    );
}

#[tokio::test]
async fn engine_own_budget_resume_rechecks_limit() {
    let mut fixture = EngineFixture::new(
        &["done"],
        &[SCRIPTED_COMPLETE],
        Some(ScriptedFault::ParentOwnBudgetAfterTools),
    )
    .await;
    let (tracker, factory) = real_goal_accounting(&fixture);
    fixture.run_with_factory(factory.clone()).await.unwrap();
    assert_eq!(fixture.task().await.status, TaskStatus::Paused);
    fixture.driver.script.lock().unwrap().fault = Some(ScriptedFault::ParentOwnBudgetBeforeWork);
    for raise in [false, true] {
        if raise {
            assert_eq!(
                fixture
                    .store
                    .update_session_goal_limits(
                        fixture.scope.task_id(),
                        fixture.scope.session_id(),
                        fixture.task().await.execution_epoch,
                        Some(100),
                        None,
                    )
                    .await
                    .unwrap(),
                GoalTransitionResult::Applied
            );
        }
        let (_, request) = fixture
            .runtime
            .submit(
                &host_settings(&fixture.config),
                matrix_ingress(),
                fixture.driver.clone(),
                GoalCommand::Resume { response: None },
            )
            .await
            .unwrap()
            .into_parts();
        let request = request.unwrap();
        fixture.scope = request.scope().clone();
        fixture.request = Some(request);
        fixture.run_with_factory(factory.clone()).await.unwrap();
        if !raise {
            assert_eq!(fixture.task().await.status, TaskStatus::Paused);
            assert_eq!(
                tracker
                    .get_strict_usage_totals_for_task_with_pricing(fixture.scope.task_id())
                    .unwrap()
                    .0,
                12
            );
        }
    }
    assert_eq!(fixture.task().await.status, TaskStatus::Completed);
}

#[tokio::test]
async fn engine_own_budget_stale_pause_preserves_refusal() {
    let mut fixture =
        EngineFixture::new(&[], &[], Some(ScriptedFault::ParentOwnBudgetAfterTools)).await;
    rusqlite::Connection::open(&fixture.driver.control_db)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER ignore_fixture_pause BEFORE UPDATE OF status ON tasks \
         WHEN NEW.status = 'paused' BEGIN SELECT RAISE(IGNORE); END",
        )
        .unwrap();
    let (_tracker, factory) = real_goal_accounting(&fixture);
    let error = fixture.run_with_factory(factory).await.unwrap_err();
    let rendered = format!("{error:#}");
    assert!(rendered.contains("Goal budget is exhausted"));
    assert!(rendered.contains("Goal budget pause lost its execution fence"));
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
}

#[tokio::test]
async fn engine_own_budget_pause_write_failure_preserves_refusal() {
    let mut fixture =
        EngineFixture::new(&[], &[], Some(ScriptedFault::ParentOwnBudgetAfterTools)).await;
    fixture.reject_status_write("paused");
    let (_tracker, factory) = real_goal_accounting(&fixture);
    let error = fixture.run_with_factory(factory).await.unwrap_err();
    let rendered = format!("{error:#}");
    assert!(rendered.contains("Goal budget is exhausted"));
    assert!(rendered.contains("fixture status write failed"));
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
}

#[tokio::test]
async fn engine_own_budget_checkpoint_preserves_replacement() {
    let mut fixture = EngineFixture::new(
        &[],
        &[],
        Some(ScriptedFault::ReplaceDuringOwnBudgetCheckpoint),
    )
    .await;
    let (_tracker, factory) = real_goal_accounting(&fixture);
    let outcome = fixture.run_with_factory(factory).await.unwrap();
    assert!(matches!(
        outcome,
        zeroclaw_goal::GoalExecutionOutcome::Fenced
    ));
    let current = fixture.task().await;
    assert_eq!(current.id, "fixture-replacement-goal");
    assert_eq!(current.status, TaskStatus::Running);
}

#[tokio::test]
async fn engine_own_budget_checkpoint_preserves_competing_cancel() {
    let mut fixture = EngineFixture::new(
        &[],
        &[],
        Some(ScriptedFault::CancelDuringOwnBudgetCheckpoint),
    )
    .await;
    let (_tracker, factory) = real_goal_accounting(&fixture);
    let outcome = fixture.run_with_factory(factory).await.unwrap();
    assert!(matches!(
        outcome,
        zeroclaw_goal::GoalExecutionOutcome::Fenced
    ));
    assert_eq!(fixture.task().await.status, TaskStatus::Cancelled);
}

#[tokio::test]
async fn engine_own_budget_checkpoint_preserves_competing_pause() {
    let mut fixture = EngineFixture::new(
        &[],
        &[],
        Some(ScriptedFault::PauseDuringOwnBudgetCheckpoint),
    )
    .await;
    let (_tracker, factory) = real_goal_accounting(&fixture);
    let outcome = fixture.run_with_factory(factory).await.unwrap();
    assert!(matches!(
        outcome,
        zeroclaw_goal::GoalExecutionOutcome::Fenced
    ));
    assert_eq!(fixture.task().await.status, TaskStatus::Paused);
    let goal = fixture
        .store
        .get_goal_task(fixture.scope.task_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(goal.pause_reason, Some(GoalPauseReason::OperatorPaused));
}

#[tokio::test]
async fn engine_own_budget_unknown_usage_never_checkpoints() {
    let mut fixture =
        EngineFixture::new(&[], &[], Some(ScriptedFault::ParentOwnBudgetUnknown)).await;
    let (_tracker, factory) = real_goal_accounting(&fixture);
    let error = fixture.run_with_factory(factory).await.unwrap_err();
    assert!(format!("{error:#}").contains("accounting"));
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_outcome_unknown")
    );
    assert!(
        !fixture
            .steps()
            .iter()
            .any(|step| matches!(step, ScriptedStep::Checkpoint(_)))
    );
}

#[tokio::test]
async fn engine_own_budget_checkpoint_failure_fails_with_original_detail() {
    let mut fixture = EngineFixture::new(
        &[],
        &[],
        Some(ScriptedFault::ParentOwnBudgetCheckpointFails),
    )
    .await;
    let (_tracker, factory) = real_goal_accounting(&fixture);
    let error = fixture.run_with_factory(factory).await.unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("Goal budget is exhausted"));
    assert!(message.contains("fixture cannot checkpoint"));
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("parent_checkpoint_failed")
    );
}

#[tokio::test]
async fn engine_own_budget_refusal_checkpoints_before_pause() {
    let mut fixture =
        EngineFixture::new(&[], &[], Some(ScriptedFault::ParentOwnBudgetAfterTools)).await;
    let (_tracker, factory) = real_goal_accounting(&fixture);
    let outcome = fixture.run_with_factory(factory).await.unwrap();
    assert!(matches!(
        outcome,
        zeroclaw_goal::GoalExecutionOutcome::BudgetPaused
    ));
    assert_eq!(fixture.task().await.status, TaskStatus::Paused);
    assert!(
        fixture
            .steps()
            .contains(&ScriptedStep::Checkpoint(TaskStatus::Running))
    );
    assert_eq!(
        fixture.history(),
        vec![
            ("assistant".into(), "fixture tool call".into()),
            ("tool".into(), "fixture tool result".into()),
        ]
    );
}

#[tokio::test]
async fn engine_clean_parent_spend_refusal_pauses_resumably() {
    let mut fixture =
        EngineFixture::new(&[], &[], Some(ScriptedFault::ParentSpendRefusalFixture)).await;
    fixture.run().await.unwrap();
    let task = fixture.task().await;
    assert_eq!(task.status, TaskStatus::Paused);
    assert_eq!(task.execution_epoch, fixture.scope.execution_epoch() + 1);
    let goal = fixture
        .store
        .get_goal_task(fixture.scope.task_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(goal.pause_reason, Some(GoalPauseReason::BudgetExhausted));
    assert!(
        goal.blockers
            .iter()
            .any(|blocker| { blocker.kind == zeroclaw_goal::task::GoalBlockerKind::Budget })
    );
}

#[tokio::test]
async fn engine_clean_verifier_spend_refusal_preserves_candidate_and_pauses() {
    let mut fixture = EngineFixture::new(
        &["answer"],
        &[],
        Some(ScriptedFault::VerifierSpendRefusalFixture),
    )
    .await;
    fixture.run().await.unwrap();
    assert_eq!(fixture.task().await.status, TaskStatus::Paused);
    assert_eq!(
        fixture.history(),
        vec![("assistant".into(), "answer".into())]
    );
    let goal = fixture
        .store
        .get_goal_task(fixture.scope.task_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(goal.pause_reason, Some(GoalPauseReason::BudgetExhausted));
}

#[tokio::test]
async fn engine_spend_refusal_is_rechecked_on_resume() {
    let mut fixture = EngineFixture::new(
        &["done"],
        &[SCRIPTED_COMPLETE],
        Some(ScriptedFault::ParentSpendRefusalFixture),
    )
    .await;
    fixture.run().await.unwrap();
    let initial_epoch = fixture.task().await.execution_epoch;
    for clear_limit in [false, true] {
        if clear_limit {
            fixture.driver.script.lock().unwrap().fault = None;
        }
        let (_, request) = fixture
            .runtime
            .submit(
                &host_settings(&fixture.config),
                matrix_ingress(),
                fixture.driver.clone(),
                GoalCommand::Resume { response: None },
            )
            .await
            .unwrap()
            .into_parts();
        let request = request.unwrap();
        fixture.scope = request.scope().clone();
        fixture.request = Some(request);
        fixture.run().await.unwrap();
        if !clear_limit {
            assert_eq!(fixture.task().await.status, TaskStatus::Paused);
            assert!(fixture.history().is_empty());
            assert!(fixture.task().await.execution_epoch > initial_epoch);
        }
    }
    assert_eq!(fixture.task().await.status, TaskStatus::Completed);
    assert_eq!(fixture.history(), vec![("assistant".into(), "done".into())]);
}

#[tokio::test]
async fn engine_unclean_spend_refusal_remains_terminal() {
    let mut fixture =
        EngineFixture::new(&[], &[], Some(ScriptedFault::ParentUncleanSpendRefusal)).await;
    let error = fixture.run().await.unwrap_err();
    assert!(format!("{error:#}").contains("fixture ordinary spend limit reached"));
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
}

#[tokio::test]
async fn engine_paired_spend_refusal_checkpoints_history_before_pause() {
    let mut fixture = EngineFixture::new(
        &["done"],
        &[SCRIPTED_COMPLETE],
        Some(ScriptedFault::ParentPairedSpendRefusal),
    )
    .await;
    fixture.run().await.unwrap();
    assert_eq!(fixture.task().await.status, TaskStatus::Paused);
    assert_eq!(
        fixture.history(),
        vec![
            ("assistant".into(), "fixture tool call".into()),
            ("tool".into(), "fixture tool result".into()),
        ]
    );
    assert!(
        fixture
            .driver
            .script
            .lock()
            .unwrap()
            .steps
            .contains(&ScriptedStep::Checkpoint(TaskStatus::Running))
    );
    fixture.driver.script.lock().unwrap().fault = None;
    let (_, request) = fixture
        .runtime
        .submit(
            &host_settings(&fixture.config),
            matrix_ingress(),
            fixture.driver.clone(),
            GoalCommand::Resume { response: None },
        )
        .await
        .unwrap()
        .into_parts();
    let request = request.unwrap();
    fixture.scope = request.scope().clone();
    fixture.request = Some(request);
    fixture.run().await.unwrap();
    assert_eq!(fixture.task().await.status, TaskStatus::Completed);
    assert_eq!(
        fixture.history(),
        vec![
            ("assistant".into(), "fixture tool call".into()),
            ("tool".into(), "fixture tool result".into()),
            ("assistant".into(), "done".into()),
        ]
    );
}

#[tokio::test]
async fn engine_failed_refusal_checkpoint_preserves_budget_error_and_fails() {
    let mut fixture =
        EngineFixture::new(&[], &[], Some(ScriptedFault::ParentCheckpointFails)).await;
    let error = fixture.run().await.unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("fixture ordinary spend limit reached"));
    assert!(message.contains("fixture cannot checkpoint"));
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
}

#[tokio::test]
async fn engine_unclean_refusal_with_unknown_usage_never_checkpoints() {
    let mut fixture = EngineFixture::new(
        &[],
        &[],
        Some(ScriptedFault::ParentUncleanSpendRefusalWithUnknownUsage),
    )
    .await;
    let error = fixture.run().await.unwrap_err();
    assert!(format!("{error:#}").contains("outcome of an earlier Goal model call is unknown"));
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_outcome_unknown")
    );
    assert!(!format!("{error:#}").contains("fixture cannot checkpoint"));
    assert!(fixture.history().is_empty());
}

#[tokio::test]
async fn engine_checkpoint_does_not_overwrite_a_concurrent_operator_pause() {
    let mut fixture =
        EngineFixture::new(&[], &[], Some(ScriptedFault::PauseDuringRefusalCheckpoint)).await;
    fixture.run().await.unwrap();
    assert_eq!(fixture.task().await.status, TaskStatus::Paused);
    let goal = fixture
        .store
        .get_goal_task(fixture.scope.task_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(goal.pause_reason, Some(GoalPauseReason::OperatorPaused));
}

#[tokio::test]
async fn engine_spend_refusal_with_unknown_usage_remains_terminal() {
    let mut fixture = EngineFixture::new(
        &[],
        &[],
        Some(ScriptedFault::ParentSpendRefusalWithUnknownUsage),
    )
    .await;
    let error = fixture.run().await.unwrap_err();
    assert!(format!("{error:#}").contains("fixture ordinary spend limit reached"));
    assert!(format!("{error:#}").contains("outcome of an earlier Goal model call is unknown"));
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_outcome_unknown")
    );
}

#[tokio::test]
async fn engine_spend_refusal_does_not_replace_operator_pause() {
    let mut fixture =
        EngineFixture::new(&[], &[], Some(ScriptedFault::PauseThenSpendRefusal)).await;
    fixture.run().await.unwrap();
    assert_eq!(fixture.task().await.status, TaskStatus::Paused);
    let goal = fixture
        .store
        .get_goal_task(fixture.scope.task_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(goal.pause_reason, Some(GoalPauseReason::OperatorPaused));
}

#[tokio::test]
async fn engine_spend_pause_write_failure_keeps_the_original_refusal() {
    let mut fixture =
        EngineFixture::new(&[], &[], Some(ScriptedFault::ParentSpendRefusalFixture)).await;
    fixture.reject_status_write("paused");
    let error = fixture.run().await.unwrap_err();
    assert!(format!("{error:#}").contains("fixture ordinary spend limit reached"));
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("lifecycle_persistence_failed")
    );
}

#[tokio::test]
async fn engine_parent_operation_error_keeps_its_classification() {
    // This error occurs before any physical provider attempt is recorded.
    let mut fixture = EngineFixture::new(&[], &[], Some(ScriptedFault::ParentError)).await;
    let error = fixture.run().await.unwrap_err();
    assert!(format!("{error:#}").contains("Goal parent operation failed"));
    assert!(format!("{error:#}").contains("fixture provider failed"));
    assert_eq!(fixture.steps(), vec![ScriptedStep::Parent(Vec::new())]);
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("parent_operation_failed")
    );
}

#[tokio::test]
async fn engine_classifies_real_anthropic_fallback_accounting() {
    use std::collections::HashMap;

    const CHILD_ENV: &str = "ZEROCLAW_GOAL_ANTHROPIC_FALLBACK_TEST_CHILD";
    if std::env::var_os(CHILD_ENV).is_none() {
        // The provider's HTTP-client cache is process-wide and must not reuse
        // connections owned by another test's Tokio runtime.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "engine_classifies_real_anthropic_fallback_accounting",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .output()
            .expect("run isolated Anthropic Goal test");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "isolated test failed: {}\n{stdout}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let cases = [
        AnthropicCase::Handoff,
        AnthropicCase::UnmatchedHandoff,
        AnthropicCase::HandoffRefusal,
        AnthropicCase::NoHandoff,
        AnthropicCase::OverflowingNativeInput,
        AnthropicCase::MissingTerminalModel,
        AnthropicCase::CompleteRefusal,
        AnthropicCase::CompleteHandoff,
        AnthropicCase::CompleteHandoffStreamed,
        AnthropicCase::UnattributedTerminal,
        AnthropicCase::CostLimitedUnpricedHandoff,
    ];
    for (case, ingress) in cases.into_iter().flat_map(|case| {
        [matrix_ingress(), zerocode_ingress("main")].map(|ingress| (case, ingress))
    }) {
        let overflow = matches!(case, AnthropicCase::OverflowingNativeInput);
        let cost_limited_unpriced = matches!(case, AnthropicCase::CostLimitedUnpricedHandoff);
        let mut fixture = EngineFixture::with_ingress(
            &[],
            &[SCRIPTED_COMPLETE],
            Some(ScriptedFault::ParentAnthropic(case)),
            ingress,
        )
        .await;
        assert_eq!(
            fixture
                .store
                .update_session_goal_limits(
                    fixture.scope.task_id(),
                    fixture.scope.session_id(),
                    fixture.scope.execution_epoch(),
                    (!overflow).then_some(1_000),
                    cost_limited_unpriced.then_some(1.0),
                )
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        let (tracker, _) = real_goal_accounting(&fixture);
        let mut rates = HashMap::from([
            ("model-a.input".to_owned(), 1.0),
            ("model-a.output".to_owned(), 2.0),
            ("model-a.cached_input".to_owned(), 0.5),
            ("model-a.cache_write".to_owned(), 1.5),
            ("model-b.input".to_owned(), 3.0),
            ("model-b.output".to_owned(), 4.0),
            ("(unattributed).input".to_owned(), 99.0),
            ("(unattributed).output".to_owned(), 99.0),
        ]);
        if overflow {
            rates.insert("model-b.cached_input".to_owned(), 0.5);
        }
        if cost_limited_unpriced {
            rates.remove("model-b.input");
            rates.remove("model-b.output");
        }
        let pricing = Arc::new(HashMap::from([("primary".to_owned(), rates)]));
        let factory = Arc::new(
            zeroclaw_runtime::goal_accounting::RuntimeGoalOperationAccountingFactory::new(
                fixture.store.clone() as Arc<dyn GoalTaskRegistry>,
                Arc::clone(&tracker),
                "main",
                Arc::new(
                    zeroclaw_runtime::goal_accounting::ModelProviderGoalUsagePricer::new(
                        Arc::clone(&pricing),
                    ),
                ),
            )
            .unwrap(),
        );
        let streamed = matches!(case, AnthropicCase::CompleteHandoffStreamed);
        let result = if streamed {
            use zeroclaw_runtime::agent::cost::{
                TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext,
            };
            let context = ToolLoopCostTrackingContext::new(Arc::clone(&tracker), pricing);
            TOOL_LOOP_COST_TRACKING_CONTEXT
                .scope(Some(context), fixture.run_with_factory(factory))
                .await
        } else {
            fixture.run_with_factory(factory).await
        };
        let steps = fixture.steps();
        assert_eq!(
            steps
                .iter()
                .filter(|step| matches!(step, ScriptedStep::Parent(_)))
                .count(),
            1
        );
        let complete_refusal = matches!(case, AnthropicCase::CompleteRefusal);
        let no_handoff = matches!(case, AnthropicCase::NoHandoff);
        let complete_handoff = matches!(
            case,
            AnthropicCase::CompleteHandoff | AnthropicCase::CompleteHandoffStreamed
        );
        let unattributed = matches!(case, AnthropicCase::UnattributedTerminal);
        let chain = matches!(
            case,
            AnthropicCase::MissingTerminalModel
                | AnthropicCase::CompleteRefusal
                | AnthropicCase::CompleteHandoff
                | AnthropicCase::CompleteHandoffStreamed
                | AnthropicCase::UnattributedTerminal
                | AnthropicCase::CostLimitedUnpricedHandoff
        );
        if cost_limited_unpriced {
            assert!(result.is_err(), "{case:?}");
            assert_eq!(fixture.task().await.status, TaskStatus::Failed);
            assert_eq!(
                fixture.reason().await.as_deref(),
                Some("pricing_unavailable")
            );
            assert!(matches!(
                steps.as_slice(),
                [ScriptedStep::Parent(_), ScriptedStep::AdmissionRefused(message)]
                    if message.contains("Goal cost budget lacks complete pricing")
            ));
        } else if !no_handoff && !complete_handoff {
            assert!(result.is_err(), "{case:?}");
            if complete_refusal {
                assert!(
                    result
                        .as_ref()
                        .unwrap_err()
                        .downcast_ref::<zeroclaw_api::model_provider::ModelRefusalError>()
                        .is_some()
                );
            }
            assert_eq!(fixture.task().await.status, TaskStatus::Failed);
            assert_eq!(
                fixture.reason().await.as_deref(),
                Some(if complete_refusal {
                    "parent_operation_failed"
                } else {
                    "accounting_outcome_unknown"
                }),
                "{case:?}"
            );
            assert!(
                !steps
                    .iter()
                    .any(|step| matches!(step, ScriptedStep::Verifier(_)))
            );
        } else {
            assert!(result.is_ok(), "{case:?}: {result:?}");
            assert_eq!(fixture.task().await.status, TaskStatus::Completed);
            assert!(
                steps
                    .iter()
                    .any(|step| matches!(step, ScriptedStep::Verifier(_)))
            );
        }
        let goal = fixture
            .store
            .get_goal_task(fixture.scope.task_id())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            goal.accounting_state,
            if no_handoff || complete_handoff || complete_refusal || cost_limited_unpriced {
                GoalAccountingState::Complete
            } else {
                GoalAccountingState::OutcomeUnknown
            }
        );
        assert_eq!(
            tracker
                .get_strict_usage_totals_for_task_with_pricing(fixture.scope.task_id())
                .unwrap()
                .0,
            if overflow {
                u64::MAX
            } else if streamed {
                34
            } else if chain {
                165
            } else {
                55
            }
        );
        let rows = fixture.cost_records();
        assert_eq!(rows.len(), if chain { 2 } else { 1 }, "{case:?}");
        assert!(
            rows[..rows.len() - 1]
                .iter()
                .all(|row| row.usage.pricing_available)
        );
        if chain {
            assert_eq!(rows[0].usage.model, "model-a");
            assert_eq!(rows[0].usage.total_tokens, if streamed { 17 } else { 110 });
        }
        let terminal = rows.last().unwrap();
        if overflow {
            assert_eq!(terminal.usage.input_tokens, u64::MAX);
            assert_eq!(terminal.usage.output_tokens, 0);
            assert_eq!(terminal.usage.cached_input_tokens, 1);
        } else {
            assert_eq!(terminal.usage.total_tokens, if streamed { 17 } else { 55 });
        }
        assert_eq!(
            terminal.usage.model,
            if no_handoff {
                "model-a"
            } else if unattributed {
                "(unattributed)"
            } else {
                "model-b"
            }
        );
        if unattributed || cost_limited_unpriced {
            assert!(!terminal.usage.pricing_available);
            assert_eq!(terminal.usage.unpriced_tokens, 55);
            assert_eq!(terminal.usage.cost_usd, 0.0);
        } else {
            assert!(terminal.usage.pricing_available);
        }
        if complete_handoff && !streamed {
            assert!((rows[0].usage.cost_usd - 0.00012).abs() < 1e-12);
            assert!((terminal.usage.cost_usd - 0.00017).abs() < 1e-12);
        }
        if streamed {
            assert!(rows.iter().all(|row| {
                row.task_id.as_deref() == Some(fixture.scope.task_id())
                    && row.provider_ref.as_deref() == Some("primary")
            }));
            assert_eq!(rows[0].usage.input_tokens, 15);
            assert_eq!(rows[0].usage.cached_input_tokens, 4);
            assert_eq!(rows[0].usage.cache_creation_input_tokens, 1);
            assert!((rows[0].usage.cost_usd - 0.000_017_5).abs() < 1e-12);
            assert!((terminal.usage.cost_usd - 0.000_056).abs() < 1e-12);

            let script = fixture.driver.script.lock().unwrap();
            let usage: Vec<_> = script
                .events
                .iter()
                .filter_map(|event| match event {
                    zeroclaw_api::agent::TurnEvent::Usage {
                        provider_ref,
                        model,
                        input_tokens,
                        output_tokens,
                        cost_usd,
                        accepted,
                        ..
                    } => Some((
                        provider_ref,
                        model,
                        *input_tokens,
                        *output_tokens,
                        *cost_usd,
                        *accepted,
                    )),
                    _ => None,
                })
                .collect();
            assert_eq!(usage.len(), 2);
            assert_eq!(
                (
                    usage[0].0.as_str(),
                    usage[0].1.as_str(),
                    usage[0].2,
                    usage[0].3,
                    usage[0].5
                ),
                ("primary", "model-a", Some(15), Some(2), false)
            );
            assert_eq!(
                (
                    usage[1].0.as_str(),
                    usage[1].1.as_str(),
                    usage[1].2,
                    usage[1].3,
                    usage[1].5
                ),
                ("primary", "model-b", Some(12), Some(5), true)
            );
            assert!((usage[0].4.unwrap() - rows[0].usage.cost_usd).abs() < 1e-12);
            assert!((usage[1].4.unwrap() - terminal.usage.cost_usd).abs() < 1e-12);
        }
    }
}

fn isolate_anthropic_chargeability_case(name: &str, marker: &str) -> bool {
    if std::env::var_os(marker).is_some() {
        return false;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--test-threads=1", "--nocapture"])
        .env(marker, "1")
        .output()
        .expect("run isolated Anthropic Goal test");
    assert!(
        output.status.success(),
        "isolated test failed: {}\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

async fn check_engine_fallback_chargeability(case: AnthropicCase) {
    use std::collections::HashMap;

    let mut fixture = EngineFixture::new(
        &[],
        &[SCRIPTED_COMPLETE],
        Some(ScriptedFault::ParentAnthropic(case)),
    )
    .await;
    assert_eq!(
        fixture
            .store
            .update_session_goal_limits(
                fixture.scope.task_id(),
                fixture.scope.session_id(),
                fixture.scope.execution_epoch(),
                Some(2_000),
                Some(1.0),
            )
            .await
            .unwrap(),
        GoalTransitionResult::Applied
    );
    let (tracker, _) = real_goal_accounting(&fixture);
    let pricing = Arc::new(HashMap::from([(
        "primary".to_owned(),
        HashMap::from([
            ("model-a.input".to_owned(), 1.0),
            ("model-a.output".to_owned(), 2.0),
            ("model-b.input".to_owned(), 3.0),
            ("model-b.output".to_owned(), 4.0),
        ]),
    )]));
    let factory = Arc::new(
        zeroclaw_runtime::goal_accounting::RuntimeGoalOperationAccountingFactory::new(
            fixture.store.clone() as Arc<dyn GoalTaskRegistry>,
            Arc::clone(&tracker),
            "main",
            Arc::new(zeroclaw_runtime::goal_accounting::ModelProviderGoalUsagePricer::new(pricing)),
        )
        .unwrap(),
    );
    let result = fixture.run_with_factory(factory).await;
    let known_unbilled = matches!(
        case,
        AnthropicCase::KnownUnbilledFallback | AnthropicCase::KnownUnbilledFallbackStreamed
    );
    let missing_output = matches!(case, AnthropicCase::MissingOutputFallback);
    if known_unbilled {
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(fixture.task().await.status, TaskStatus::Completed);
        assert!(
            fixture
                .steps()
                .iter()
                .any(|step| matches!(step, ScriptedStep::Verifier(_)))
        );
    } else {
        assert!(result.is_err());
        assert_eq!(fixture.task().await.status, TaskStatus::Failed);
        assert_eq!(
            fixture.reason().await.as_deref(),
            Some(if missing_output {
                "accounting_missing_or_invalid"
            } else {
                "pricing_unavailable"
            })
        );
        assert!(
            !fixture
                .steps()
                .iter()
                .any(|step| matches!(step, ScriptedStep::Verifier(_)))
        );
    }
    let goal = fixture
        .store
        .get_goal_task(fixture.scope.task_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        goal.accounting_state,
        if missing_output {
            GoalAccountingState::Invalid
        } else {
            GoalAccountingState::Complete
        }
    );
    if matches!(case, AnthropicCase::KnownUnbilledFallbackStreamed) {
        let script = fixture.driver.script.lock().unwrap();
        let prior = script.events.iter().find_map(|event| match event {
            zeroclaw_api::agent::TurnEvent::Usage {
                model,
                cost_usd,
                accepted,
                ..
            } if model == "model-a" && !accepted => Some(*cost_usd),
            _ => None,
        });
        assert_eq!(
            prior,
            Some(Some(0.0)),
            "the declined attempt is visibly free"
        );
        return;
    }
    let rows: Vec<zeroclaw_config::cost::types::CostRecord> =
        std::fs::read_to_string(&fixture.driver.ledger_file)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].usage.total_tokens, 535);
    assert_eq!(rows[0].usage.pricing_available, known_unbilled);
    assert_eq!(
        rows[0].usage.unpriced_tokens,
        if known_unbilled { 0 } else { 535 }
    );
    assert_eq!(rows[0].usage.cost_usd, 0.0);
    assert_eq!(rows[1].usage.total_tokens, 676);
    assert!((rows[1].usage.cost_usd - 0.002292).abs() < 1e-12);
}

#[tokio::test]
async fn engine_known_unbilled_fallback_completes_with_exact_usage() {
    if isolate_anthropic_chargeability_case(
        "engine_known_unbilled_fallback_completes_with_exact_usage",
        "ZEROCLAW_ENGINE_UNBILLED_TEST_CHILD",
    ) {
        return;
    }
    check_engine_fallback_chargeability(AnthropicCase::KnownUnbilledFallback).await;
}

#[tokio::test]
async fn engine_streams_known_unbilled_fallback_as_zero_cost() {
    if isolate_anthropic_chargeability_case(
        "engine_streams_known_unbilled_fallback_as_zero_cost",
        "ZEROCLAW_ENGINE_UNBILLED_STREAM_TEST_CHILD",
    ) {
        return;
    }
    check_engine_fallback_chargeability(AnthropicCase::KnownUnbilledFallbackStreamed).await;
}

#[tokio::test]
async fn engine_unknown_fallback_charge_stops_cost_limited_goal() {
    if isolate_anthropic_chargeability_case(
        "engine_unknown_fallback_charge_stops_cost_limited_goal",
        "ZEROCLAW_ENGINE_UNKNOWN_CHARGE_TEST_CHILD",
    ) {
        return;
    }
    check_engine_fallback_chargeability(AnthropicCase::UnknownChargeFallback).await;
}

#[tokio::test]
async fn engine_missing_output_fails_accounting_without_pricing_unknown_charge() {
    if isolate_anthropic_chargeability_case(
        "engine_missing_output_fails_accounting_without_pricing_unknown_charge",
        "ZEROCLAW_ENGINE_MISSING_OUTPUT_TEST_CHILD",
    ) {
        return;
    }
    check_engine_fallback_chargeability(AnthropicCase::MissingOutputFallback).await;
}

#[tokio::test]
async fn engine_unattributed_terminal_refusal_never_becomes_known_free() {
    if isolate_anthropic_chargeability_case(
        "engine_unattributed_terminal_refusal_never_becomes_known_free",
        "ZEROCLAW_ENGINE_UNATTRIBUTED_REFUSAL_CHILD",
    ) {
        return;
    }
    let mut fixture = EngineFixture::new(
        &[],
        &[],
        Some(ScriptedFault::ParentAnthropic(
            AnthropicCase::UnattributedTerminalRefusal,
        )),
    )
    .await;
    let (_tracker, factory) = real_goal_accounting(&fixture);
    let result = fixture.run_with_factory(factory).await;
    assert!(result.is_err());
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert!(
        !fixture
            .steps()
            .iter()
            .any(|step| matches!(step, ScriptedStep::Verifier(_)))
    );
    let goal = fixture
        .store
        .get_goal_task(fixture.scope.task_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(goal.accounting_state, GoalAccountingState::OutcomeUnknown);
    let rows: Vec<zeroclaw_config::cost::types::CostRecord> =
        std::fs::read_to_string(&fixture.driver.ledger_file)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].usage.total_tokens, 412);
    assert!(!rows[1].usage.pricing_available);
    assert_eq!(rows[1].usage.unpriced_tokens, 412);
}

async fn check_engine_all_refused(category: &'static str, terminal_cost: Option<f64>) {
    use std::collections::HashMap;

    let mut fixture = EngineFixture::new(
        &[],
        &[],
        Some(ScriptedFault::ParentAnthropic(AnthropicCase::AllRefused(
            category,
        ))),
    )
    .await;
    let (tracker, _) = real_goal_accounting(&fixture);
    let pricing = Arc::new(HashMap::from([(
        "primary".to_owned(),
        HashMap::from([
            ("model-a.input".to_owned(), 1.0),
            ("model-a.output".to_owned(), 2.0),
            ("model-b.input".to_owned(), 3.0),
            ("model-b.output".to_owned(), 4.0),
        ]),
    )]));
    let factory = Arc::new(
        zeroclaw_runtime::goal_accounting::RuntimeGoalOperationAccountingFactory::new(
            fixture.store.clone() as Arc<dyn GoalTaskRegistry>,
            tracker,
            "main",
            Arc::new(zeroclaw_runtime::goal_accounting::ModelProviderGoalUsagePricer::new(pricing)),
        )
        .unwrap(),
    );
    let result = fixture.run_with_factory(factory).await;
    assert!(result.is_err());
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("parent_operation_failed")
    );
    assert!(
        !fixture
            .steps()
            .iter()
            .any(|step| matches!(step, ScriptedStep::Verifier(_)))
    );
    let rows: Vec<zeroclaw_config::cost::types::CostRecord> =
        std::fs::read_to_string(&fixture.driver.ledger_file)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].usage.total_tokens, 412);
    assert_eq!(rows[1].usage.pricing_available, terminal_cost.is_some());
    assert!((rows[1].usage.cost_usd - terminal_cost.unwrap_or(0.0)).abs() < 1e-12);
    assert_eq!(
        rows[1].usage.unpriced_tokens,
        if terminal_cost.is_some() { 0 } else { 412 }
    );
    assert_eq!(rows[0].usage.total_tokens, 535);
    assert!(rows[0].usage.pricing_available);
    assert_eq!(rows[0].usage.cost_usd, 0.0);
}

#[tokio::test]
async fn engine_all_refused_unbilled_remains_parent_failure() {
    if isolate_anthropic_chargeability_case(
        "engine_all_refused_unbilled_remains_parent_failure",
        "ZEROCLAW_ENGINE_ALL_UNBILLED_CHILD",
    ) {
        return;
    }
    check_engine_all_refused("cyber", Some(0.0)).await;
}

#[tokio::test]
async fn engine_all_refused_billed_remains_parent_failure() {
    if isolate_anthropic_chargeability_case(
        "engine_all_refused_billed_remains_parent_failure",
        "ZEROCLAW_ENGINE_ALL_BILLED_CHILD",
    ) {
        return;
    }
    check_engine_all_refused("bio", Some(0.001236)).await;
}

#[tokio::test]
async fn engine_all_refused_unknown_remains_parent_failure() {
    if isolate_anthropic_chargeability_case(
        "engine_all_refused_unknown_remains_parent_failure",
        "ZEROCLAW_ENGINE_ALL_UNKNOWN_CHILD",
    ) {
        return;
    }
    check_engine_all_refused("unrecognized", None).await;
}

#[tokio::test]
async fn engine_verifier_accounting_failure_fails_as_accounting_after_the_candidate_is_durable() {
    // Verifier accounting failure leaves the already appended parent response.
    let mut fixture = EngineFixture::new(
        &["final answer"],
        &[],
        Some(ScriptedFault::VerifierAccountingFailure),
    )
    .await;
    let error = fixture.run().await.unwrap_err();
    assert!(format!("{error:#}").contains("fixture pricing failed"));
    assert_eq!(
        fixture.steps(),
        vec![
            ScriptedStep::Parent(Vec::new()),
            ScriptedStep::Append(
                "final answer".into(),
                TaskStatus::Running,
                fixture.scope.execution_epoch()
            ),
            ScriptedStep::Verifier("final answer".into()),
        ]
    );
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_missing_or_invalid")
    );
    assert_eq!(
        fixture.history(),
        vec![("assistant".into(), "final answer".into())]
    );
}

#[tokio::test]
async fn engine_verifier_operation_error_keeps_its_classification() {
    // Ordinary verifier errors remain distinct from typed accounting failures.
    let mut fixture =
        EngineFixture::new(&["answer"], &[], Some(ScriptedFault::VerifierError)).await;
    let error = fixture.run().await.unwrap_err();
    let rendered = format!("{error:#}");
    assert!(rendered.contains("Goal verifier operation failed"));
    assert!(rendered.contains("fixture verifier failed"));
    assert!(
        !error
            .chain()
            .any(|cause| cause.is::<GoalAccountingFailure>())
    );
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("verifier_operation_failed")
    );
    assert_eq!(
        fixture.steps(),
        vec![
            ScriptedStep::Parent(Vec::new()),
            ScriptedStep::Append(
                "answer".into(),
                TaskStatus::Running,
                fixture.scope.execution_epoch()
            ),
            ScriptedStep::Verifier("answer".into()),
        ]
    );
    assert_eq!(
        fixture.history(),
        vec![("assistant".into(), "answer".into())]
    );
}

#[tokio::test]
async fn engine_verifier_error_after_a_winning_pause_keeps_both_errors_and_the_pause() {
    // A verifier failure cannot overwrite a committed pause or lose its cause.
    let mut fixture = EngineFixture::new(
        &["answer"],
        &[],
        Some(ScriptedFault::PauseThenVerifierError),
    )
    .await;
    let epoch = fixture.scope.execution_epoch();
    let error = fixture.run().await.unwrap_err();
    let rendered = format!("{error:#}");
    assert!(rendered.contains("fixture verifier failed"));
    assert!(rendered.contains("Goal verifier operation failed"));
    assert!(rendered.contains("Goal failure lost its execution fence"));
    assert_eq!(
        fixture.steps(),
        vec![
            ScriptedStep::Parent(Vec::new()),
            ScriptedStep::Append("answer".into(), TaskStatus::Running, epoch),
            ScriptedStep::Verifier("answer".into()),
        ]
    );
    let task = fixture.task().await;
    assert_eq!(task.status, TaskStatus::Paused);
    assert_eq!(task.execution_epoch, epoch + 1);
    assert_eq!(
        fixture
            .store
            .get_goal_task(fixture.scope.task_id())
            .await
            .unwrap()
            .unwrap()
            .pause_reason,
        Some(GoalPauseReason::OperatorPaused)
    );
    assert!(fixture.reason().await.is_none());
    assert_eq!(
        fixture.history(),
        vec![("assistant".into(), "answer".into())]
    );
}

#[tokio::test]
async fn engine_parent_error_after_a_winning_pause_keeps_both_errors_and_the_pause() {
    // A failed stale-epoch terminal write preserves both errors and the pause.
    let mut fixture = EngineFixture::new(&[], &[], Some(ScriptedFault::PauseThenParentError)).await;
    let epoch = fixture.scope.execution_epoch();
    let error = fixture.run().await.unwrap_err();
    let rendered = format!("{error:#}");
    assert!(rendered.contains("fixture provider failed"));
    assert!(rendered.contains("Goal parent operation failed"));
    assert!(rendered.contains("Goal failure lost its execution fence"));
    assert_eq!(fixture.steps(), vec![ScriptedStep::Parent(Vec::new())]);
    let task = fixture.task().await;
    assert_eq!(task.status, TaskStatus::Paused);
    assert_eq!(task.execution_epoch, epoch + 1);
    assert_eq!(
        fixture
            .store
            .get_goal_task(fixture.scope.task_id())
            .await
            .unwrap()
            .unwrap()
            .pause_reason,
        Some(GoalPauseReason::OperatorPaused)
    );
    assert!(fixture.reason().await.is_none());
    assert!(fixture.history().is_empty());
}

#[tokio::test]
async fn execution_lease_must_match_trusted_ingress_after_revalidation() {
    let config = valid_goal_config(true);
    let ingress = matrix_ingress();
    let driver = Arc::new(WrongExecutionLeaseDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        returned_session_key: GoalSessionKey::zero_code("wrong-session").unwrap(),
        execution_acquires: AtomicUsize::new(0),
    });
    let scope = GoalExecutionScope::new("goal-1", ingress.session_key().durable_id(), 1).unwrap();
    let host = GoalExecutionHost::new();
    let submission = host
        .submit(
            &host_settings(&config),
            ingress,
            driver.clone(),
            GoalCommand::Status,
        )
        .await
        .unwrap();

    let checkpoint = GoalParentTurnCheckpoint::new();
    let error = match host
        .acquire_execution(&host_settings(&config), submission, &scope, &checkpoint)
        .await
    {
        Ok(_) => panic!("mismatched execution lease must be rejected"),
        Err(error) => error,
    };

    assert!(error.to_string().contains("lease session key"));
    assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn disabled_goal_mode_cannot_acquire_an_execution_lease() {
    let config = valid_goal_config(false);
    let enabled_config = valid_goal_config(true);
    let ingress = matrix_ingress();
    let driver = recording_driver(&ingress);
    let scope = GoalExecutionScope::new("goal-1", ingress.session_key().durable_id(), 1).unwrap();
    let host = GoalExecutionHost::new();
    let submission = host
        .submit(
            &host_settings(&enabled_config),
            ingress,
            driver.clone(),
            GoalCommand::Status,
        )
        .await
        .unwrap();

    let checkpoint = GoalParentTurnCheckpoint::new();
    let error = match host
        .acquire_execution(&host_settings(&config), submission, &scope, &checkpoint)
        .await
    {
        Ok(_) => panic!("disabled Goal Mode must not acquire an execution lease"),
        Err(error) => error,
    };

    assert!(error.to_string().contains("disabled"));
    assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn exact_driver_binding_and_typed_command_are_preserved() {
    let config = valid_goal_config(true);
    let ingress = matrix_ingress();
    let driver = Arc::new(RecordingDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        binds: AtomicUsize::new(0),
        execution_acquires: AtomicUsize::new(0),
    });
    let command = GoalCommand::Pause { immediate: false };

    let submission = GoalExecutionHost::new()
        .submit(
            &host_settings(&config),
            ingress.clone(),
            driver.clone(),
            command.clone(),
        )
        .await
        .unwrap();

    assert_eq!(submission.ingress(), &ingress);
    assert_eq!(submission.command(), &command);
    assert_eq!(driver.binds.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn submission_debug_does_not_expose_goal_text_or_raw_principals() {
    let config = valid_goal_config(true);
    let ingress = matrix_ingress();
    let submission = GoalExecutionHost::new()
        .submit(
            &host_settings(&config),
            ingress.clone(),
            recording_driver(&ingress),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "private stop condition".into(),
            },
        )
        .await
        .unwrap();

    let debug = format!("{submission:?}");
    assert!(debug.contains("surface: Matrix"));
    assert!(debug.contains("command_kind: \"start\""));
    assert!(!debug.contains("private stop condition"));
    assert!(!debug.contains("@test-user:example.org"));

    let ingress_debug = format!("{ingress:?}");
    assert!(!ingress_debug.contains("@test-user:example.org"));
    let scope_debug = format!(
        "{:?}",
        GoalExecutionScope::new(
            "goal-1",
            "matrix_room__room_example_org__test-user_example_org",
            1
        )
        .unwrap()
    );
    assert!(!scope_debug.contains("test-user_example_org"));
    let parent_debug = format!(
        "{:?}",
        GoalParentTurn {
            kind: GoalParentTurnKind::Start,
            objective: "private stop condition".into(),
            working_history: Vec::new(),
        }
    );
    assert!(!parent_debug.contains("private stop condition"));
    let verifier_debug = format!(
        "{:?}",
        GoalVerifierTurn {
            objective: "private stop condition".into(),
            candidate: "private candidate".into(),
        }
    );
    assert!(!verifier_debug.contains("private stop condition"));
    assert!(!verifier_debug.contains("private candidate"));
}

#[test]
fn identical_raw_ids_from_matrix_and_zerocode_are_not_the_same_session() {
    let matrix = GoalSessionKey::matrix("matrix_shared-id").unwrap();
    let zerocode = GoalSessionKey::zero_code("shared-id").unwrap();

    assert_ne!(matrix, zerocode);
    assert_ne!(matrix.durable_id(), zerocode.durable_id());
}

#[test]
fn matrix_history_key_must_already_use_the_canonical_session_form() {
    let raw = "matrix_room:!room:example.org:@test-user:example.org";

    assert!(GoalSessionKey::matrix(raw).is_err());
    assert!(GoalSessionKey::matrix(" matrix_room").is_err());
    assert!(GoalSessionKey::zero_code(" same-session").is_err());
}

#[test]
fn trusted_ingress_rejects_invalid_or_cross_surface_authority() {
    let matrix_key =
        GoalSessionKey::matrix("matrix_room__room_example_org__test-user_example_org").unwrap();
    let matrix_principal = GoalIngressPrincipal::Matrix {
        raw_mxid: "@test-user:example.org".into(),
    };

    assert!(
        GoalIngressContext::trusted(
            matrix_key.clone(),
            "",
            "matrix:primary",
            matrix_principal.clone(),
        )
        .is_err()
    );
    assert!(
        GoalIngressContext::trusted(matrix_key.clone(), "main", "", matrix_principal.clone(),)
            .is_err()
    );
    assert!(
        GoalIngressContext::trusted(
            matrix_key.clone(),
            "main",
            "matrix:primary",
            GoalIngressPrincipal::Matrix {
                raw_mxid: " ".into(),
            },
        )
        .is_err()
    );
    assert!(
        GoalIngressContext::trusted(
            matrix_key,
            "main",
            "matrix:primary",
            GoalIngressPrincipal::ZeroCode {
                tui_id: "connection".into(),
            },
        )
        .is_err()
    );
}

#[test]
fn trusted_ingress_rejects_noncanonical_principal_identity() {
    let session_key =
        GoalSessionKey::matrix("matrix_room__room_example_org__test-user_example_org").unwrap();

    let error = GoalIngressContext::trusted(
        session_key,
        "main",
        "matrix:primary",
        GoalIngressPrincipal::Matrix {
            raw_mxid: " @test-user:example.org ".into(),
        },
    )
    .unwrap_err();

    assert!(error.to_string().contains("not canonical"));
}

#[test]
fn host_settings_do_not_cache_config_debug_content() {
    let config = goal_config(
        true,
        "openai.default",
        ConfigGoalBudgetLimits {
            token_limit: Some(100),
            cost_limit_usd: Some(1.0),
        },
    );
    let settings = GoalHostSettings::from_config(&config, 42, "test-boot").unwrap();
    let rendered = format!("{settings:?}");
    assert!(!rendered.contains("gpt-test"));
    assert!(!rendered.contains("openai.default"));
}

#[test]
fn invalid_and_zero_only_default_limits_do_not_admit_a_budget() {
    for (tokens, cost) in [
        (Some(i64::MAX as u64 + 1), None),
        (None, Some(-1.0)),
        (None, Some(f64::NAN)),
    ] {
        let mut config = valid_goal_config(true);
        config.goal.default_token_limit = tokens;
        config.goal.default_cost_limit_usd = cost;
        assert!(config.goal.validate().is_err());
    }
    let mut config = valid_goal_config(true);
    config.goal.default_token_limit = Some(0);
    config.goal.default_cost_limit_usd = None;
    assert!(matches!(
        config.goal.default_budget().unwrap(),
        zeroclaw_config::goal::GoalDefaultBudget::Unconfigured
    ));
}

#[test]
fn host_settings_rejects_a_blank_boot_id() {
    let config = goal_config(
        true,
        "openai.default",
        ConfigGoalBudgetLimits {
            token_limit: Some(100),
            cost_limit_usd: Some(1.0),
        },
    );
    assert!(GoalHostSettings::from_config(&config, 42, " \t\n").is_err());
}

#[test]
fn execution_scope_rejects_blank_ids_and_nonpositive_epochs() {
    assert!(GoalExecutionScope::new("", "matrix_session", 1).is_err());
    assert!(GoalExecutionScope::new("goal-1", "", 1).is_err());
    assert!(GoalExecutionScope::new(" goal-1", "matrix_session", 1).is_err());
    assert!(GoalExecutionScope::new("goal-1", "matrix_session ", 1).is_err());
    assert!(GoalExecutionScope::new("goal-1", "matrix_session", 0).is_err());
}

#[tokio::test]
async fn controller_submission_future_is_send() {
    fn assert_send<T: Send>(_: T) {}

    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let controller = GoalController::new(store as Arc<dyn GoalTaskRegistry>);
    let config = valid_goal_config(true);
    let ingress = matrix_ingress();
    let submission = GoalExecutionHost::new()
        .submit(
            &host_settings(&config),
            ingress.clone(),
            recording_driver(&ingress),
            GoalCommand::Status,
        )
        .await
        .unwrap();

    assert_send(controller.submit(&host_settings(&config), &submission));
}

#[tokio::test]
async fn controller_uses_only_a_host_validated_submission_for_lifecycle_transitions() {
    let config = valid_goal_config(true);
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let controller = GoalController::new(store.clone() as Arc<dyn GoalTaskRegistry>);
    let ingress = matrix_ingress();
    let driver = Arc::new(RecordingDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        binds: AtomicUsize::new(0),
        execution_acquires: AtomicUsize::new(0),
    });
    let host = GoalExecutionHost::new();

    let start = host
        .submit(
            &host_settings(&config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "stop when the implementation is complete".into(),
            },
        )
        .await
        .unwrap();
    let (response, _start) = controller
        .submit_for_execution(&host_settings(&config), start)
        .await
        .unwrap();
    let GoalResponse::Started(started) = response else {
        panic!("expected a started Goal");
    };
    assert_eq!(started.execution_epoch, 1);
    assert_eq!(started.token_limit, Some(100));
    assert_eq!(started.cost_limit_usd, Some(1.0));
    let stored_task = store
        .current_goal_for_session(&ingress.session_key().durable_id())
        .await
        .unwrap()
        .expect("the started Goal must be current");
    let stored_goal = store
        .get_goal_task(&started.task_id)
        .await
        .unwrap()
        .expect("the started Goal extension must exist");
    assert_eq!(
        stored_task.principal_id.as_deref(),
        Some("@test-user:example.org")
    );
    assert_eq!(
        stored_goal.objective,
        "stop when the implementation is complete"
    );

    let pause = host
        .submit(
            &host_settings(&config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Pause { immediate: false },
        )
        .await
        .unwrap();
    let GoalResponse::Paused(paused) = controller
        .submit(&host_settings(&config), &pause)
        .await
        .unwrap()
    else {
        panic!("expected a paused Goal");
    };
    assert_eq!(paused.execution_epoch, 2);

    let resume = host
        .submit(
            &host_settings(&config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Resume { response: None },
        )
        .await
        .unwrap();
    let GoalResponse::Resumed(resumed) = controller
        .submit(&host_settings(&config), &resume)
        .await
        .unwrap()
    else {
        panic!("expected a resumed Goal");
    };
    assert_eq!(resumed.execution_epoch, 3);

    let cancel = host
        .submit(
            &host_settings(&config),
            ingress,
            driver,
            GoalCommand::Cancel,
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&config), &cancel)
            .await
            .unwrap(),
        GoalResponse::Cancelled(_)
    ));
}

#[tokio::test]
async fn controller_distinguishes_active_goals_from_terminal_goals_with_unsettled_operations() {
    let config = valid_goal_config(true);
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let controller = GoalController::new(store.clone() as Arc<dyn GoalTaskRegistry>);
    let ingress = matrix_ingress();
    let driver = recording_driver(&ingress);
    let host = GoalExecutionHost::new();

    let start_command = || GoalCommand::Start {
        paused: false,
        budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
        objective: "finish the assigned task".into(),
    };
    let start = host
        .submit(
            &host_settings(&config),
            ingress.clone(),
            driver.clone(),
            start_command(),
        )
        .await
        .unwrap();
    let GoalResponse::Started(started) = controller
        .submit(&host_settings(&config), &start)
        .await
        .unwrap()
    else {
        panic!("expected a started Goal");
    };

    let active_start = host
        .submit(
            &host_settings(&config),
            ingress.clone(),
            driver.clone(),
            start_command(),
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&config), &active_start)
            .await
            .unwrap(),
        GoalResponse::AlreadyActive
    ));

    assert_eq!(
        store
            .admit_pending_operation(
                &started.task_id,
                &ingress.session_key().durable_id(),
                started.execution_epoch,
                "operation-under-settlement",
            )
            .await
            .unwrap(),
        GoalTransitionResult::Applied
    );
    let cancel = host
        .submit(
            &host_settings(&config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Cancel,
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&config), &cancel)
            .await
            .unwrap(),
        GoalResponse::Cancelled(_)
    ));

    let terminal_start = host
        .submit(&host_settings(&config), ingress, driver, start_command())
        .await
        .unwrap();
    let GoalResponse::Terminal(terminal) = controller
        .submit(&host_settings(&config), &terminal_start)
        .await
        .unwrap()
    else {
        panic!("a terminal Goal with an unsettled operation must not be called active");
    };
    assert_eq!(terminal.status, TaskStatus::Cancelled);
    assert!(!terminal.resumable);
}

#[tokio::test]
async fn resume_projects_a_paused_goal_that_is_not_yet_resumable() {
    let config = valid_goal_config(true);
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let controller = GoalController::new(store.clone() as Arc<dyn GoalTaskRegistry>);
    let ingress = matrix_ingress();
    let driver = recording_driver(&ingress);
    let host = GoalExecutionHost::new();

    let start = host
        .submit(
            &host_settings(&config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "finish the assigned task".into(),
            },
        )
        .await
        .unwrap();
    let GoalResponse::Started(started) = controller
        .submit(&host_settings(&config), &start)
        .await
        .unwrap()
    else {
        panic!("expected a started Goal");
    };
    assert_eq!(
        store
            .admit_pending_operation(
                &started.task_id,
                &ingress.session_key().durable_id(),
                started.execution_epoch,
                "operation-still-settling",
            )
            .await
            .unwrap(),
        GoalTransitionResult::Applied
    );

    // Only an immediate operator pause may fence this unsettled operation;
    // plain pause belongs to the supervisor's settled-turn checkpoint.
    let pause = host
        .submit(
            &host_settings(&config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Pause { immediate: true },
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&config), &pause)
            .await
            .unwrap(),
        GoalResponse::Paused(_)
    ));

    let resume = host
        .submit(
            &host_settings(&config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Resume { response: None },
        )
        .await
        .unwrap();
    let GoalResponse::Status(status) = controller
        .submit(&host_settings(&config), &resume)
        .await
        .unwrap()
    else {
        panic!("resume must project the durable non-resumable paused state");
    };
    assert_eq!(status.status, TaskStatus::Paused);
    assert!(!status.resumable);

    assert_eq!(
        store
            .settle_pending_operation(
                &started.task_id,
                &ingress.session_key().durable_id(),
                started.execution_epoch,
                "operation-still-settling",
                GoalAccountingState::Invalid,
            )
            .await
            .unwrap(),
        GoalTransitionResult::Applied
    );

    let resume = host
        .submit(
            &host_settings(&config),
            ingress,
            driver,
            GoalCommand::Resume { response: None },
        )
        .await
        .unwrap();
    let GoalResponse::Status(status) = controller
        .submit(&host_settings(&config), &resume)
        .await
        .unwrap()
    else {
        panic!("incomplete accounting must project a durable non-resumable paused state");
    };
    assert_eq!(status.status, TaskStatus::Paused);
    assert_eq!(status.accounting_state, GoalAccountingState::Invalid);
    assert!(!status.resumable);
}

#[tokio::test]
async fn controller_projects_each_command_state_without_reinterpreting_the_store() {
    let enabled_config = valid_goal_config(true);
    let disabled_config = valid_goal_config(false);
    let config = valid_goal_config(true);
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let controller = GoalController::new(store as Arc<dyn GoalTaskRegistry>);
    let ingress = matrix_ingress();
    let driver = recording_driver(&ingress);
    let host = GoalExecutionHost::new();

    let help = host
        .submit(
            &host_settings(&disabled_config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Help,
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&disabled_config), &help)
            .await
            .unwrap(),
        GoalResponse::Disabled
    ));
    let disabled_status = host
        .submit(
            &host_settings(&disabled_config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Status,
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&disabled_config), &disabled_status)
            .await
            .unwrap(),
        GoalResponse::Disabled
    ));

    let absent = host
        .submit(
            &host_settings(&config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Status,
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&enabled_config), &absent)
            .await
            .unwrap(),
        GoalResponse::NoCurrentGoal
    ));

    let start = host
        .submit(
            &host_settings(&config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "finish the assigned task".into(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&enabled_config), &start)
            .await
            .unwrap(),
        GoalResponse::Started(_)
    ));

    for (command, expected) in [
        (GoalCommand::Status, "status"),
        (GoalCommand::Budget, "budget"),
    ] {
        let submission = host
            .submit(
                &host_settings(&enabled_config),
                ingress.clone(),
                driver.clone(),
                command,
            )
            .await
            .unwrap();
        let response = controller
            .submit(&host_settings(&enabled_config), &submission)
            .await
            .unwrap();
        assert!(
            matches!(
                (&response, expected),
                (GoalResponse::Status(_), "status") | (GoalResponse::Budget(_), "budget")
            ),
            "unexpected response for {expected}: {response:?}"
        );
    }

    let update = host
        .submit(
            &host_settings(&config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::SetBudget(zeroclaw_commands::goal::GoalBudgetSelection::Limits(
                zeroclaw_commands::goal::GoalBudgetLimits {
                    token_limit: Some(7),
                    cost_limit_usd: None,
                },
            )),
        )
        .await
        .unwrap();
    let GoalResponse::BudgetUpdated(updated) = controller
        .submit(&host_settings(&enabled_config), &update)
        .await
        .unwrap()
    else {
        panic!("expected the guarded budget update projection");
    };
    assert_eq!(updated.token_limit, Some(7));
    assert_eq!(updated.cost_limit_usd, None);

    let pause = host
        .submit(
            &host_settings(&config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Pause { immediate: false },
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&enabled_config), &pause)
            .await
            .unwrap(),
        GoalResponse::Paused(_)
    ));
    let pause_again = host
        .submit(
            &host_settings(&config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Pause { immediate: false },
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&enabled_config), &pause_again)
            .await
            .unwrap(),
        GoalResponse::AlreadyPaused(_)
    ));

    let cancel = host
        .submit(
            &host_settings(&config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Cancel,
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&enabled_config), &cancel)
            .await
            .unwrap(),
        GoalResponse::Cancelled(_)
    ));
    let cancel_again = host
        .submit(
            &host_settings(&config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Cancel,
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&enabled_config), &cancel_again)
            .await
            .unwrap(),
        GoalResponse::AlreadyCancelled(_)
    ));
    let terminal_status = host
        .submit(
            &host_settings(&config),
            ingress,
            driver,
            GoalCommand::Status,
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&enabled_config), &terminal_status)
            .await
            .unwrap(),
        GoalResponse::Terminal(_)
    ));
}

#[tokio::test]
async fn local_help_does_not_bind_a_live_session_when_goal_mode_is_enabled() {
    let config = valid_goal_config(true);
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let controller = GoalController::new(store as Arc<dyn GoalTaskRegistry>);
    let ingress = matrix_ingress();
    let driver = recording_driver(&ingress);

    let submission = GoalExecutionHost::new()
        .submit(
            &host_settings(&config),
            ingress,
            driver.clone(),
            GoalCommand::Help,
        )
        .await
        .unwrap();

    assert_eq!(submission.command(), &GoalCommand::Help);
    assert_eq!(driver.binds.load(Ordering::SeqCst), 0);
    assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);
    assert!(matches!(
        controller
            .submit(&host_settings(&config), &submission)
            .await
            .unwrap(),
        GoalResponse::Help
    ));
}

#[tokio::test]
async fn runtime_does_not_create_execution_for_read_only_goal_commands() {
    let config = valid_goal_config(true);
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let runtime = GoalRuntime::new(store as Arc<dyn GoalTaskRegistry>);
    let settings = host_settings(&config);
    let ingress = matrix_ingress();
    let driver = Arc::new(ExecutionDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        execution_acquires: AtomicUsize::new(0),
        delivered: Arc::new(AtomicUsize::new(0)),
    });

    let (response, execution) = runtime
        .submit(&settings, ingress, driver.clone(), GoalCommand::Status)
        .await
        .unwrap()
        .into_parts();
    assert!(matches!(response, GoalResponse::NoCurrentGoal));
    assert!(execution.is_none());
    assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn runtime_start_without_budget_defaults_returns_budget_required_without_execution() {
    use zeroclaw_commands::goal::{GoalBudgetLimits, GoalBudgetSelection};

    // Missing defaults stop admission without handing off execution; explicit limits admit it.
    for ingress in [matrix_ingress(), zerocode_ingress("main")] {
        let session_id = ingress.session_key().durable_id();
        let mut config = valid_goal_config(true);
        config.goal.default_token_limit = None;
        config.goal.default_cost_limit_usd = None;
        let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
        let runtime = GoalRuntime::new(store.clone() as Arc<dyn GoalTaskRegistry>);
        let settings = host_settings(&config);
        let driver = Arc::new(ExecutionDriver {
            binding: GoalSessionBinding::new(ingress.session_key().clone()),
            execution_acquires: AtomicUsize::new(0),
            delivered: Arc::new(AtomicUsize::new(0)),
        });

        let (response, execution) = runtime
            .submit(
                &settings,
                ingress.clone(),
                driver.clone(),
                GoalCommand::Start {
                    paused: false,
                    budget: GoalBudgetSelection::Defaults,
                    objective: "start without configured budget defaults".into(),
                },
            )
            .await
            .unwrap()
            .into_parts();
        assert!(matches!(response, GoalResponse::BudgetRequired));
        assert!(execution.is_none());
        assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);
        assert!(
            store
                .current_goal_for_session(&session_id)
                .await
                .unwrap()
                .is_none()
        );

        let (response, execution) = runtime
            .submit(
                &settings,
                ingress,
                driver.clone(),
                GoalCommand::Start {
                    paused: false,
                    budget: GoalBudgetSelection::Limits(GoalBudgetLimits {
                        token_limit: Some(10),
                        cost_limit_usd: None,
                    }),
                    objective: "start with explicit budget limits".into(),
                },
            )
            .await
            .unwrap()
            .into_parts();
        assert!(matches!(response, GoalResponse::Started(_)));
        assert!(execution.is_some());
        assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn runtime_rejects_dangling_verifier_for_start_and_resume_but_allows_status() {
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let runtime = GoalRuntime::new(store.clone() as Arc<dyn GoalTaskRegistry>);
    let ingress = matrix_ingress();
    let driver = recording_driver(&ingress);
    let invalid = goal_config(
        true,
        "openai.missing",
        ConfigGoalBudgetLimits {
            token_limit: Some(100),
            cost_limit_usd: Some(1.0),
        },
    );

    for command in [
        GoalCommand::Start {
            paused: false,
            budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
            objective: "must not start".into(),
        },
        GoalCommand::Resume { response: None },
    ] {
        let error = match runtime
            .submit(
                &host_settings(&invalid),
                ingress.clone(),
                driver.clone(),
                command,
            )
            .await
        {
            Ok(_) => panic!("invalid verifier must reject Start and Resume"),
            Err(error) => error,
        };
        assert_admission_error(
            error,
            ConfigApiCode::DanglingReference,
            "goal.verifier.model_provider",
        );
    }

    assert_eq!(driver.binds.load(Ordering::SeqCst), 0);
    assert!(
        store
            .current_goal_for_session(&ingress.session_key().durable_id())
            .await
            .unwrap()
            .is_none(),
        "rejected Start and Resume must not create a goal row"
    );

    let (response, execution) = runtime
        .submit(
            &host_settings(&invalid),
            ingress,
            driver.clone(),
            GoalCommand::Status,
        )
        .await
        .unwrap()
        .into_parts();
    assert!(matches!(response, GoalResponse::NoCurrentGoal));
    assert!(execution.is_none());
    assert_eq!(driver.binds.load(Ordering::SeqCst), 1);
    assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn runtime_rechecks_dangling_verifier_before_execution_acquisition() {
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let runtime = GoalRuntime::new(store as Arc<dyn GoalTaskRegistry>);
    let ingress = matrix_ingress();
    let driver = Arc::new(ExecutionDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        execution_acquires: AtomicUsize::new(0),
        delivered: Arc::new(AtomicUsize::new(0)),
    });
    let valid = valid_goal_config(true);
    let (response, request) = runtime
        .submit(
            &host_settings(&valid),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "acquire only while the verifier remains configured".into(),
            },
        )
        .await
        .unwrap()
        .into_parts();
    assert!(matches!(response, GoalResponse::Started(_)));
    let request = match request {
        Some(request) => request,
        None => panic!("a valid Start must return its execution request"),
    };

    let invalid = goal_config(
        true,
        "openai.missing",
        ConfigGoalBudgetLimits {
            token_limit: Some(100),
            cost_limit_usd: Some(1.0),
        },
    );
    let error = match runtime
        .acquire_execution(
            &host_settings(&invalid),
            request,
            &GoalParentTurnCheckpoint::new(),
        )
        .await
    {
        Ok(_) => panic!("dangling verifier must refuse execution acquisition"),
        Err(error) => error,
    };
    assert_admission_error(
        error,
        ConfigApiCode::DanglingReference,
        "goal.verifier.model_provider",
    );
    assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);
    // Settlement after a refused acquisition belongs to the later executor.

    let fresh_store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let fresh_runtime = GoalRuntime::new(fresh_store as Arc<dyn GoalTaskRegistry>);
    let fresh_ingress = matrix_ingress();
    let fresh_driver = Arc::new(ExecutionDriver {
        binding: GoalSessionBinding::new(fresh_ingress.session_key().clone()),
        execution_acquires: AtomicUsize::new(0),
        delivered: Arc::new(AtomicUsize::new(0)),
    });
    let fresh_valid = valid_goal_config(true);
    let (response, request) = fresh_runtime
        .submit(
            &host_settings(&fresh_valid),
            fresh_ingress,
            fresh_driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "acquire with fresh valid settings".into(),
            },
        )
        .await
        .unwrap()
        .into_parts();
    assert!(matches!(response, GoalResponse::Started(_)));
    let request = match request {
        Some(request) => request,
        None => panic!("a valid Start must return its execution request"),
    };
    let acquisition_settings = host_settings(&fresh_valid);
    let lease = fresh_runtime
        .acquire_execution(
            &acquisition_settings,
            request,
            &GoalParentTurnCheckpoint::new(),
        )
        .await
        .unwrap();
    drop(lease);
    assert_eq!(fresh_driver.execution_acquires.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn same_zerocode_session_retains_goal_control_after_agent_alias_refresh() {
    let config = valid_goal_config(true);
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let controller = GoalController::new(store.clone() as Arc<dyn GoalTaskRegistry>);
    let host = GoalExecutionHost::new();
    let first_ingress = zerocode_ingress("alpha");
    let first_driver = recording_driver(&first_ingress);

    let start = host
        .submit(
            &host_settings(&config),
            first_ingress,
            first_driver,
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "finish the assigned task".into(),
            },
        )
        .await
        .unwrap();
    let GoalResponse::Started(started) = controller
        .submit(&host_settings(&config), &start)
        .await
        .unwrap()
    else {
        panic!("expected a started Goal");
    };
    let stored_task = store
        .current_goal_for_session("rpc_same-live-session")
        .await
        .unwrap()
        .expect("the started Goal must be current");
    assert_eq!(stored_task.id, started.task_id);
    assert_eq!(stored_task.principal_id, None);

    let refreshed_ingress = zerocode_ingress("beta");
    let refreshed_driver = recording_driver(&refreshed_ingress);
    let status = host
        .submit(
            &host_settings(&config),
            refreshed_ingress.clone(),
            refreshed_driver.clone(),
            GoalCommand::Status,
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&config), &status)
            .await
            .unwrap(),
        GoalResponse::Status(_)
    ));

    let cancel = host
        .submit(
            &host_settings(&config),
            refreshed_ingress.clone(),
            refreshed_driver.clone(),
            GoalCommand::Cancel,
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&config), &cancel)
            .await
            .unwrap(),
        GoalResponse::Cancelled(_)
    ));

    let replacement = host
        .submit(
            &host_settings(&config),
            refreshed_ingress,
            refreshed_driver,
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "finish the reassigned task".into(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&config), &replacement)
            .await
            .unwrap(),
        GoalResponse::Started(_)
    ));
}

#[tokio::test]
async fn matrix_goal_control_requires_the_exact_raw_principal_after_key_normalization() {
    let config = valid_goal_config(true);
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let controller = GoalController::new(store.clone() as Arc<dyn GoalTaskRegistry>);
    let shared_key = "matrix__r_example_org__a_b_example_org";
    let first_ingress = GoalIngressContext::trusted(
        GoalSessionKey::matrix(shared_key).unwrap(),
        "main",
        "matrix:primary",
        GoalIngressPrincipal::Matrix {
            raw_mxid: "@a.b:example.org".into(),
        },
    )
    .unwrap();
    let colliding_ingress = GoalIngressContext::trusted(
        GoalSessionKey::matrix(shared_key).unwrap(),
        "main",
        "matrix:primary",
        GoalIngressPrincipal::Matrix {
            raw_mxid: "@a_b:example.org".into(),
        },
    )
    .unwrap();
    let host = GoalExecutionHost::new();

    let first_start = host
        .submit(
            &host_settings(&config),
            first_ingress.clone(),
            recording_driver(&first_ingress),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "finish the assigned task".into(),
            },
        )
        .await
        .unwrap();
    let GoalResponse::Started(started) = controller
        .submit(&host_settings(&config), &first_start)
        .await
        .unwrap()
    else {
        panic!("owner should be able to start the Goal");
    };

    for command in [
        GoalCommand::Status,
        GoalCommand::Objective,
        GoalCommand::SetObjective {
            objective: "An objective from another principal".into(),
        },
        GoalCommand::Budget,
        GoalCommand::SetBudget(zeroclaw_commands::goal::GoalBudgetSelection::Unlimited),
        GoalCommand::Pause { immediate: false },
        GoalCommand::Pause { immediate: true },
        GoalCommand::Resume {
            response: Some("a response from another principal".into()),
        },
        GoalCommand::Cancel,
    ] {
        let submission = host
            .submit(
                &host_settings(&config),
                colliding_ingress.clone(),
                recording_driver(&colliding_ingress),
                command,
            )
            .await
            .unwrap();
        assert_eq!(
            controller
                .submit(&host_settings(&config), &submission)
                .await
                .unwrap(),
            GoalResponse::SessionUnavailable
        );
    }
    let runtime = GoalRuntime::new(store.clone() as Arc<dyn GoalTaskRegistry>);
    let supervisor = Arc::new(GoalExecutionSupervisor::new(Arc::new(
        runtime.execution_engine(Arc::new(ScriptedAccountingFactory)),
    )));
    for command in [
        GoalCommand::Start {
            paused: false,
            budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
            objective: "finish a different task".into(),
        },
        GoalCommand::Objective,
        GoalCommand::SetObjective {
            objective: "An objective from another principal".into(),
        },
        GoalCommand::Pause { immediate: false },
        GoalCommand::Resume { response: None },
        GoalCommand::SetBudget(zeroclaw_commands::goal::GoalBudgetSelection::Unlimited),
    ] {
        let admission = supervisor
            .admit_control(
                &host_settings(&config),
                colliding_ingress.clone(),
                recording_driver(&colliding_ingress),
                command,
            )
            .await
            .unwrap();
        let zeroclaw_goal::GoalControlAdmission::Direct(submission) = admission else {
            panic!("a colliding principal must not queue a Goal control");
        };
        assert!(matches!(
            submission.response(),
            GoalResponse::SessionUnavailable
        ));
    }
    let colliding_start = host
        .submit(
            &host_settings(&config),
            colliding_ingress.clone(),
            recording_driver(&colliding_ingress),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "finish a different task".into(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&config), &colliding_start)
            .await
            .unwrap(),
        GoalResponse::SessionUnavailable
    ));

    let first_status = host
        .submit(
            &host_settings(&config),
            first_ingress.clone(),
            recording_driver(&first_ingress),
            GoalCommand::Status,
        )
        .await
        .unwrap();
    assert_eq!(
        controller
            .submit(&host_settings(&config), &first_status)
            .await
            .unwrap(),
        GoalResponse::Status(zeroclaw_goal::GoalStatusProjection {
            objective: Some("finish the assigned task".into()),
            ..started
        })
    );

    let first_cancel = host
        .submit(
            &host_settings(&config),
            first_ingress.clone(),
            recording_driver(&first_ingress),
            GoalCommand::Cancel,
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&config), &first_cancel)
            .await
            .unwrap(),
        GoalResponse::Cancelled(_)
    ));

    let colliding_terminal_replacement = host
        .submit(
            &host_settings(&config),
            colliding_ingress.clone(),
            recording_driver(&colliding_ingress),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "replace another principal's terminal goal".into(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&config), &colliding_terminal_replacement)
            .await
            .unwrap(),
        GoalResponse::SessionUnavailable
    ));

    let first_terminal_status = host
        .submit(
            &host_settings(&config),
            first_ingress.clone(),
            recording_driver(&first_ingress),
            GoalCommand::Status,
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&config), &first_terminal_status)
            .await
            .unwrap(),
        GoalResponse::Terminal(_)
    ));

    let first_terminal_replacement = host
        .submit(
            &host_settings(&config),
            first_ingress.clone(),
            recording_driver(&first_ingress),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "replace the owner's terminal goal".into(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&config), &first_terminal_replacement)
            .await
            .unwrap(),
        GoalResponse::Started(_)
    ));

    let first_replacement_status = host
        .submit(
            &host_settings(&config),
            first_ingress.clone(),
            recording_driver(&first_ingress),
            GoalCommand::Status,
        )
        .await
        .unwrap();
    assert!(matches!(
        controller
            .submit(&host_settings(&config), &first_replacement_status)
            .await
            .unwrap(),
        GoalResponse::Status(_)
    ));
}

#[tokio::test]
async fn typed_start_objective_is_rejected_before_durable_write() {
    let config = valid_goal_config(true);
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let controller = GoalController::new(store.clone() as Arc<dyn GoalTaskRegistry>);
    let ingress = matrix_ingress();
    let submission = GoalExecutionHost::new()
        .submit(
            &host_settings(&config),
            ingress.clone(),
            recording_driver(&ingress),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "x".repeat(zeroclaw_commands::goal::MAX_GOAL_OBJECTIVE_CHARS + 1),
            },
        )
        .await
        .unwrap();

    assert!(
        controller
            .submit(&host_settings(&config), &submission)
            .await
            .is_err()
    );
    assert!(
        store
            .current_goal_for_session(&ingress.session_key().durable_id())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn disabled_goal_submission_does_not_acquire_a_session_lease() {
    let config = valid_goal_config(false);
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let controller = GoalController::new(store as Arc<dyn GoalTaskRegistry>);
    let ingress = matrix_ingress();
    let driver = Arc::new(LeaseDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        available_for_reconnect: Arc::new(AtomicUsize::new(1)),
    });

    let submission = GoalExecutionHost::new()
        .submit(
            &host_settings(&config),
            ingress,
            driver.clone(),
            GoalCommand::Status,
        )
        .await
        .unwrap();

    assert!(
        driver.reconnect_is_allowed(),
        "disabled Goal Mode must not contend the driver's session lease"
    );
    assert!(matches!(
        controller
            .submit(&host_settings(&config), &submission)
            .await
            .unwrap(),
        GoalResponse::Disabled
    ));
    assert!(
        driver.reconnect_is_allowed(),
        "a disabled submission carries no live-session lease"
    );
    drop(submission);
    assert!(
        driver.reconnect_is_allowed(),
        "the host never acquired a lease for disabled Goal Mode"
    );
}

#[tokio::test]
async fn session_lease_stays_held_during_a_guarded_lifecycle_mutation() {
    let config = valid_goal_config(true);
    let ingress = matrix_ingress();
    let reconnect_available = Arc::new(AtomicUsize::new(1));
    let registry = Arc::new(LeaseObservingRegistry::running_for(
        &ingress,
        reconnect_available.clone(),
    ));
    let controller = GoalController::new(registry.clone() as Arc<dyn GoalTaskRegistry>);
    let driver = Arc::new(LeaseDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        available_for_reconnect: reconnect_available,
    });

    let submission = GoalExecutionHost::new()
        .submit(
            &host_settings(&config),
            ingress,
            driver.clone(),
            GoalCommand::Pause { immediate: false },
        )
        .await
        .unwrap();

    let GoalResponse::Paused(_) = controller
        .submit(&host_settings(&config), &submission)
        .await
        .unwrap()
    else {
        panic!("expected a paused Goal");
    };
    assert_eq!(registry.pause_observed.load(Ordering::SeqCst), 1);
    assert!(
        !driver.reconnect_is_allowed(),
        "the borrowed submission must retain its exact driver proof"
    );
    drop(submission);
    assert!(
        driver.reconnect_is_allowed(),
        "the lease may release after the guarded lifecycle submission is settled"
    );
}

async fn status_for_registry(
    config: &GoalHostSettings<'_>,
    ingress: &GoalIngressContext,
    registry: Arc<LeaseObservingRegistry>,
) -> GoalResponse {
    command_for_registry(config, ingress, registry, GoalCommand::Status).await
}

async fn command_for_registry(
    config: &GoalHostSettings<'_>,
    ingress: &GoalIngressContext,
    registry: Arc<LeaseObservingRegistry>,
    command: GoalCommand,
) -> GoalResponse {
    let controller = GoalController::new(registry as Arc<dyn GoalTaskRegistry>);
    let submission = GoalExecutionHost::new()
        .submit(config, ingress.clone(), recording_driver(ingress), command)
        .await
        .unwrap();
    controller.submit(config, &submission).await.unwrap()
}

#[tokio::test]
async fn resume_acknowledges_only_its_own_committed_epoch() {
    let config = valid_goal_config(true);
    let settings = host_settings(&config);
    let ingress = matrix_ingress();
    for superseded in [false, true] {
        let mut registry =
            LeaseObservingRegistry::running_for(&ingress, Arc::new(AtomicUsize::new(1)));
        registry.task.status = TaskStatus::Paused;
        registry.task.execution_epoch = 2;
        let mut observed = registry.task.clone();
        observed.status = if superseded {
            TaskStatus::Cancelled
        } else {
            TaskStatus::Running
        };
        observed.execution_epoch = if superseded { 4 } else { 3 };
        registry.state_before_first_post_write_read = Some((observed, registry.goal.clone()));

        let response = command_for_registry(
            &settings,
            &ingress,
            Arc::new(registry),
            GoalCommand::Resume { response: None },
        )
        .await;
        match (superseded, response) {
            (true, GoalResponse::Stale) => {}
            (false, GoalResponse::Resumed(projection)) => {
                assert_eq!(projection.status, TaskStatus::Running);
                assert_eq!(projection.execution_epoch, 3);
            }
            outcome => panic!("unexpected resume acknowledgment: {outcome:?}"),
        }
    }
}

#[tokio::test]
async fn budget_acknowledges_only_its_own_limits_at_the_same_epoch() {
    use zeroclaw_commands::goal::{GoalBudgetLimits, GoalBudgetSelection};

    let config = valid_goal_config(true);
    let settings = host_settings(&config);
    let ingress = matrix_ingress();
    for superseded in [false, true] {
        let mut registry =
            LeaseObservingRegistry::running_for(&ingress, Arc::new(AtomicUsize::new(1)));
        let mut observed = registry.goal.clone();
        observed.effective_token_limit = Some(if superseded { 200 } else { 100 });
        observed.effective_cost_limit_usd = Some(0.75);
        registry.state_before_first_post_write_read = Some((registry.task.clone(), observed));

        let response = command_for_registry(
            &settings,
            &ingress,
            Arc::new(registry),
            GoalCommand::SetBudget(GoalBudgetSelection::Limits(GoalBudgetLimits {
                token_limit: Some(100),
                cost_limit_usd: Some(0.75),
            })),
        )
        .await;
        match (superseded, response) {
            (true, GoalResponse::Stale) => {}
            (false, GoalResponse::BudgetUpdated(projection)) => {
                assert_eq!(projection.execution_epoch, 1);
                assert_eq!(projection.token_limit, Some(100));
                assert_eq!(projection.cost_limit_usd, Some(0.75));
            }
            outcome => panic!("unexpected budget acknowledgment: {outcome:?}"),
        }
    }
}

#[tokio::test]
async fn status_projection_is_stale_after_same_id_resume_changes_status_and_epoch() {
    let config = valid_goal_config(true);
    let settings = host_settings(&config);
    let ingress = matrix_ingress();
    let registry = Arc::new(LeaseObservingRegistry::paused_with_change_after_goal_read(
        &ingress,
        TaskStatus::Running,
        2,
    ));

    assert!(matches!(
        status_for_registry(&settings, &ingress, registry).await,
        GoalResponse::Stale
    ));
}

#[tokio::test]
async fn status_projection_is_stale_after_same_id_terminal_status_change() {
    let config = valid_goal_config(true);
    let settings = host_settings(&config);
    let ingress = matrix_ingress();
    let registry = Arc::new(LeaseObservingRegistry::paused_with_change_after_goal_read(
        &ingress,
        TaskStatus::Cancelled,
        1,
    ));

    assert!(matches!(
        status_for_registry(&settings, &ingress, registry).await,
        GoalResponse::Stale
    ));
}

#[tokio::test]
async fn status_projection_is_stale_after_same_id_epoch_only_change() {
    let config = valid_goal_config(true);
    let settings = host_settings(&config);
    let ingress = matrix_ingress();
    let registry = Arc::new(LeaseObservingRegistry::paused_with_change_after_goal_read(
        &ingress,
        TaskStatus::Paused,
        2,
    ));

    assert!(matches!(
        status_for_registry(&settings, &ingress, registry).await,
        GoalResponse::Stale
    ));
}

#[tokio::test]
async fn status_projection_preserves_stable_running_and_paused_snapshots() {
    let config = valid_goal_config(true);
    let settings = host_settings(&config);
    let ingress = matrix_ingress();
    let mut running_fixture =
        LeaseObservingRegistry::running_for(&ingress, Arc::new(AtomicUsize::new(1)));
    running_fixture.goal.effective_token_limit = Some(100);
    running_fixture.goal.effective_cost_limit_usd = Some(0.75);
    let running = Arc::new(running_fixture);

    let GoalResponse::Status(running) = status_for_registry(&settings, &ingress, running).await
    else {
        panic!("stable running task should project as status");
    };
    assert_eq!(running.status, TaskStatus::Running);
    assert_eq!(running.execution_epoch, 1);
    assert_eq!(running.pause_reason, None);
    assert_eq!(running.token_limit, Some(100));
    assert_eq!(running.cost_limit_usd, Some(0.75));
    assert_eq!(running.accounting_state, GoalAccountingState::Complete);
    assert!(!running.resumable);

    let mut paused = LeaseObservingRegistry::running_for(&ingress, Arc::new(AtomicUsize::new(1)));
    paused.task.status = TaskStatus::Paused;
    paused.goal.pause_reason = Some(GoalPauseReason::OperatorPaused);
    paused.goal.pause_description = Some("paused by operator".to_owned());
    let GoalResponse::Status(paused) =
        status_for_registry(&settings, &ingress, Arc::new(paused)).await
    else {
        panic!("stable paused task should project as status");
    };
    assert_eq!(paused.status, TaskStatus::Paused);
    assert_eq!(paused.execution_epoch, 1);
    assert_eq!(paused.pause_reason, Some(GoalPauseReason::OperatorPaused));
    assert!(paused.resumable);
}

#[tokio::test]
async fn projection_after_terminal_replacement_is_stale_not_corrupt() {
    let config = valid_goal_config(true);
    let ingress = matrix_ingress();
    let registry = Arc::new(LeaseObservingRegistry::replaced_before_goal_read(&ingress));
    let controller = GoalController::new(registry as Arc<dyn GoalTaskRegistry>);
    let submission = GoalExecutionHost::new()
        .submit(
            &host_settings(&config),
            ingress.clone(),
            recording_driver(&ingress),
            GoalCommand::Status,
        )
        .await
        .unwrap();

    assert!(matches!(
        controller
            .submit(&host_settings(&config), &submission)
            .await
            .unwrap(),
        GoalResponse::Stale
    ));
}

#[tokio::test]
async fn execution_acquisition_releases_the_admission_lease_first() {
    let config = valid_goal_config(true);
    let ingress = matrix_ingress();
    let driver = Arc::new(LeaseDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        available_for_reconnect: Arc::new(AtomicUsize::new(1)),
    });
    let host = GoalExecutionHost::new();
    let submission = host
        .submit(
            &host_settings(&config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Status,
        )
        .await
        .unwrap();
    let scope = GoalExecutionScope::new("goal-1", ingress.session_key().durable_id(), 1).unwrap();
    let checkpoint = GoalParentTurnCheckpoint::new();

    let execution = host
        .acquire_execution(&host_settings(&config), submission, &scope, &checkpoint)
        .await
        .unwrap();
    assert!(
        !driver.reconnect_is_allowed(),
        "the execution lease must replace the released admission lease"
    );
    drop(execution);
    assert!(driver.reconnect_is_allowed());
}

#[tokio::test]
async fn supervisor_rechecks_live_config_at_acquisition_and_settles_refusal() {
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let runtime = GoalRuntime::new(store.clone() as Arc<dyn GoalTaskRegistry>);
    let live = LiveConfig::new(valid_goal_config(true));
    let settings_source = GoalHostSettingsSource::new(live.handle(), 42, "test-boot").unwrap();
    let ingress = matrix_ingress();
    let session_id = ingress.session_key().durable_id();
    let parent_started = Arc::new(Notify::new());
    let release_parent = Arc::new(Notify::new());
    let verifier_calls = Arc::new(AtomicUsize::new(0));
    let pausing = Arc::new(PausingExecutionDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        execution_acquires: AtomicUsize::new(0),
        parent_started: Arc::clone(&parent_started),
        release_parent: Arc::clone(&release_parent),
        verifier_calls: Arc::clone(&verifier_calls),
    });
    let driver = Arc::new(LiveConfigObservingDriver {
        inner: pausing,
        store: Arc::clone(&store),
        acquisitions: Mutex::new(Vec::new()),
        calls: Arc::new(OriginalOperationCounts::default()),
        events: Arc::new(Mutex::new(Vec::new())),
        published: Arc::new(Notify::new()),
    });

    let directory = TempDir::new().unwrap();
    let tracker = Arc::new(
        CostTracker::new(
            zeroclaw_config::schema::CostConfig {
                enabled: false,
                ..Default::default()
            },
            directory.path(),
        )
        .unwrap(),
    );
    let accounting_factory = Arc::new(
        RuntimeGoalOperationAccountingFactory::new(
            store.clone() as Arc<dyn GoalTaskRegistry>,
            Arc::clone(&tracker),
            "main",
            Arc::new(ModelProviderGoalUsagePricer::new(Arc::default())),
        )
        .unwrap(),
    );
    let supervisor =
        GoalExecutionSupervisor::new(Arc::new(runtime.execution_engine(accounting_factory)));
    let snapshot = live.handle().snapshot();
    let mut started = supervisor
        .submit(
            &host_settings(&snapshot),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "refuse acquisition after the verifier is removed".into(),
            },
        )
        .await
        .unwrap();
    let GoalResponse::Started(started_projection) = started.response() else {
        panic!("valid intake must admit Start");
    };
    let failed_task_id = started_projection.task_id.clone();
    let failed_scope = GoalExecutionScope::new(
        failed_task_id.as_str(),
        session_id.clone(),
        started_projection.execution_epoch,
    )
    .unwrap();
    let mut invalid = live.handle().snapshot();
    invalid.goal.verifier.model_provider = ModelProviderRef::new("openai.missing");
    live.publish(live.next_revision().unwrap(), invalid)
        .unwrap();
    assert!(
        supervisor
            .launch_after_response(&settings_source, &mut started)
            .await
            .unwrap()
            .is_none()
    );
    timeout(Duration::from_secs(1), driver.published.notified())
        .await
        .expect("the failed task's native error and failure notice must finish publication");
    let failed = timeout(Duration::from_secs(1), async {
        loop {
            let current = store
                .current_goal_for_session(&session_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(current.id, failed_task_id);
            if current.status.is_terminal() {
                break current;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("refused acquisition must settle the admitted epoch");
    assert_eq!(failed.status, TaskStatus::Failed);
    assert_eq!(
        store
            .terminal_reason_for_session_goal(&failed_task_id, &session_id)
            .await
            .unwrap()
            .as_deref(),
        Some("executor_failed")
    );
    assert_eq!(
        *driver.acquisitions.lock().unwrap(),
        vec![(
            failed_task_id.clone(),
            failed_scope.execution_epoch(),
            TaskStatus::Failed
        )]
    );
    assert_eq!(driver.inner.execution_acquires.load(Ordering::SeqCst), 1);
    assert_eq!(
        *driver.events.lock().unwrap(),
        vec!["original_config_error", "failure_notice"]
    );
    assert_eq!(driver.calls.history.load(Ordering::SeqCst), 0);
    assert_eq!(driver.calls.parent.load(Ordering::SeqCst), 0);
    assert_eq!(driver.calls.append.load(Ordering::SeqCst), 0);
    assert_eq!(driver.calls.verifier.load(Ordering::SeqCst), 0);
    assert_eq!(
        tracker
            .get_summary_for_task(&failed_task_id)
            .unwrap()
            .request_count,
        0
    );
    assert!(
        timeout(Duration::from_millis(20), parent_started.notified())
            .await
            .is_err(),
        "refused acquisition must not start a parent turn"
    );
    assert_eq!(verifier_calls.load(Ordering::SeqCst), 0);
    let goal = store.get_goal_task(&failed_task_id).await.unwrap().unwrap();
    assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
    assert!(goal.pending_call_id.is_none());
    assert!(goal.pending_call_epoch.is_none());
    let refusal = timeout(Duration::from_secs(1), supervisor.drain(&failed_scope))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(
        format!("{refusal:#}"),
        format!("acquire Goal session execution lease: {INVALID_LIVE_VERIFIER_ERROR}")
    );
    assert_eq!(driver.inner.execution_acquires.load(Ordering::SeqCst), 1);
    assert_eq!(
        *driver.events.lock().unwrap(),
        vec!["original_config_error", "failure_notice"]
    );
    drop(started);

    live.publish(live.next_revision().unwrap(), valid_goal_config(true))
        .unwrap();
    let snapshot = live.handle().snapshot();
    let mut restored = supervisor
        .submit(
            &host_settings(&snapshot),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "execute a new goal after restoring valid config".into(),
            },
        )
        .await
        .unwrap();
    let GoalResponse::Started(restored_projection) = restored.response() else {
        panic!("restored valid config must admit a new Goal");
    };
    assert_ne!(restored_projection.task_id, failed_task_id);
    let restored_task_id = restored_projection.task_id.clone();
    let restored_epoch = restored_projection.execution_epoch;
    assert!(
        supervisor
            .launch_after_response(&settings_source, &mut restored)
            .await
            .unwrap()
            .is_none()
    );
    timeout(Duration::from_secs(1), parent_started.notified())
        .await
        .expect("the restored valid config must allow the new parent to start");
    assert_eq!(
        *driver.acquisitions.lock().unwrap(),
        vec![
            (
                failed_task_id.clone(),
                failed_scope.execution_epoch(),
                TaskStatus::Failed
            ),
            (restored_task_id, restored_epoch, TaskStatus::Running),
        ]
    );
    assert_eq!(driver.inner.execution_acquires.load(Ordering::SeqCst), 2);
    assert_eq!(driver.calls.history.load(Ordering::SeqCst), 1);
    assert_eq!(driver.calls.parent.load(Ordering::SeqCst), 1);
    assert_eq!(driver.calls.append.load(Ordering::SeqCst), 0);
    assert_eq!(driver.calls.verifier.load(Ordering::SeqCst), 0);
    assert_eq!(
        *driver.events.lock().unwrap(),
        vec!["original_config_error", "failure_notice"]
    );
    assert_eq!(verifier_calls.load(Ordering::SeqCst), 0);
    let snapshot = live.handle().snapshot();
    let mut cancelled = supervisor
        .submit(
            &host_settings(&snapshot),
            ingress,
            driver.clone(),
            GoalCommand::Cancel,
        )
        .await
        .unwrap();
    assert!(matches!(
        cancelled.response(),
        GoalResponse::TransitionPending(zeroclaw_goal::GoalPendingAction::Cancel)
    ));
    release_parent.notify_one();
    assert!(matches!(
        timeout(
            Duration::from_secs(1),
            supervisor.launch_after_response(&settings_source, &mut cancelled),
        )
        .await
        .expect("cleanup must drain the admitted parent after cancellation")
        .unwrap(),
        Some(GoalResponse::Cancelled(_))
    ));
    assert_eq!(verifier_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn verifier_continue_preserves_repeated_parent_output_and_stops_after_complete() {
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let runtime = GoalRuntime::new(store.clone() as Arc<dyn GoalTaskRegistry>);
    let live = LiveConfig::new(valid_goal_config(true));
    let settings_source = GoalHostSettingsSource::new(live.handle(), 42, "test-boot").unwrap();
    let snapshot = live.handle().snapshot();
    let settings = host_settings(&snapshot);
    let ingress = matrix_ingress();
    let delivered_candidates = Arc::new(Mutex::new(Vec::new()));
    let verifier_calls = Arc::new(AtomicUsize::new(0));
    let parent_histories = Arc::new(Mutex::new(Vec::new()));
    let parent_turn_kinds = Arc::new(Mutex::new(Vec::new()));
    let driver = Arc::new(TranscriptExecutionDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        delivered_candidates: Arc::clone(&delivered_candidates),
        verifier_calls: Arc::clone(&verifier_calls),
        parent_histories: Arc::clone(&parent_histories),
        parent_turn_kinds: Arc::clone(&parent_turn_kinds),
    });
    let request = runtime
        .submit(
            &settings,
            ingress,
            driver,
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "finish the task".into(),
            },
        )
        .await
        .unwrap()
        .into_parts()
        .1
        .expect("start must yield an execution request");
    let scope = request.scope().clone();
    let directory = TempDir::new().unwrap();
    let tracker = Arc::new(
        CostTracker::new(
            zeroclaw_config::schema::CostConfig {
                enabled: false,
                ..Default::default()
            },
            directory.path(),
        )
        .unwrap(),
    );
    let engine = runtime.execution_engine(Arc::new(
        RuntimeGoalOperationAccountingFactory::new(
            store.clone() as Arc<dyn GoalTaskRegistry>,
            tracker,
            "main",
            Arc::new(ModelProviderGoalUsagePricer::new(Arc::default())),
        )
        .unwrap(),
    ));

    assert_eq!(
        engine
            .run(&settings_source, request, GoalParentTurnCheckpoint::new())
            .await
            .unwrap(),
        GoalExecutionOutcome::Completed
    );
    assert_eq!(
        delivered_candidates.lock().unwrap().as_slice(),
        [
            "parent:finish the task".to_owned(),
            "parent:finish the task".to_owned(),
        ],
        "identical parent replies remain separate delivered events"
    );
    assert_eq!(
        verifier_calls.load(Ordering::SeqCst),
        2,
        "completion after a continuation must not admit another verifier call"
    );
    {
        let histories = parent_histories.lock().unwrap();
        assert_eq!(histories.len(), 2, "Continue must run a second parent turn");
        assert_eq!(
            histories[1]
                .iter()
                .filter(|message| {
                    message.role == "assistant" && message.content == "parent:finish the task"
                })
                .count(),
            1,
            "the prior candidate must occur once despite the Agent transcript containing its final reply"
        );
        assert!(
            histories[1]
                .iter()
                .any(|message| message.content.contains("add the missing detail"))
        );
    }
    assert_eq!(
        parent_turn_kinds.lock().unwrap().as_slice(),
        &[GoalParentTurnKind::Start, GoalParentTurnKind::Continue]
    );
    assert_eq!(
        store
            .current_goal_for_session(scope.session_id())
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Completed
    );
}

async fn assert_parent_error_after_tool_batch(settle_batch: bool) {
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let runtime = GoalRuntime::new(store.clone() as Arc<dyn GoalTaskRegistry>);
    let settings = GoalHostSettingsSource::new(
        LiveConfig::new(valid_goal_config(true)).handle(),
        42,
        "test-boot",
    )
    .unwrap();
    let ingress = matrix_ingress();
    let session_id = ingress.session_key().durable_id();
    let driver = Arc::new(UnpairedParentErrorExecutionDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        settle_batch,
    });
    let request = runtime
        .submit(
            &settings.snapshot().settings(),
            ingress,
            driver,
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "finish the task".into(),
            },
        )
        .await
        .unwrap()
        .into_parts()
        .1
        .expect("start must yield an execution request");
    let directory = TempDir::new().unwrap();
    let tracker = Arc::new(
        CostTracker::new(
            zeroclaw_config::schema::CostConfig {
                enabled: false,
                ..Default::default()
            },
            directory.path(),
        )
        .unwrap(),
    );
    let engine = runtime.execution_engine(Arc::new(
        RuntimeGoalOperationAccountingFactory::new(
            store.clone() as Arc<dyn GoalTaskRegistry>,
            tracker,
            "main",
            Arc::new(ModelProviderGoalUsagePricer::new(Arc::default())),
        )
        .unwrap(),
    ));

    let error = engine
        .run(&settings, request, GoalParentTurnCheckpoint::new())
        .await
        .expect_err("the failed parent/tool pairing must fail the Goal");
    let details = format!("{error:#}");
    assert!(
        details.contains("synthetic provider failure: quota exhausted"),
        "the original parent/core error must remain in the surfaced chain: {details}"
    );
    if settle_batch {
        assert!(!details.contains("tool pairing"), "{details}");
    } else {
        assert!(details.contains("tool pairing"), "{details}");
    }

    let task = store
        .current_goal_for_session(&session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.status, TaskStatus::Failed);
    assert_eq!(
        store
            .terminal_reason_for_session_goal(&task.id, &session_id)
            .await
            .unwrap()
            .as_deref(),
        Some(if settle_batch {
            "parent_operation_failed"
        } else {
            "goal_tool_pairing_incomplete"
        })
    );
}

#[tokio::test]
async fn parent_core_error_remains_visible_when_tool_pairing_also_fails() {
    assert_parent_error_after_tool_batch(false).await;
}

#[tokio::test]
async fn failed_parent_after_paired_tool_round_keeps_parent_failure_reason() {
    assert_parent_error_after_tool_batch(true).await;
}

#[tokio::test]
async fn supervisor_immediate_pause_acknowledges_before_draining_parent() {
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let runtime = GoalRuntime::new(store.clone() as Arc<dyn GoalTaskRegistry>);
    let live = LiveConfig::new(valid_goal_config(true));
    let settings_source = GoalHostSettingsSource::new(live.handle(), 42, "test-boot").unwrap();
    let ingress = matrix_ingress();
    let parent_started = Arc::new(Notify::new());
    let release_parent = Arc::new(Notify::new());
    let verifier_calls = Arc::new(AtomicUsize::new(0));
    let driver = Arc::new(PausingExecutionDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        execution_acquires: AtomicUsize::new(0),
        parent_started: Arc::clone(&parent_started),
        release_parent: Arc::clone(&release_parent),
        verifier_calls: Arc::clone(&verifier_calls),
    });
    let directory = TempDir::new().unwrap();
    let tracker = Arc::new(
        CostTracker::new(
            zeroclaw_config::schema::CostConfig {
                enabled: false,
                ..Default::default()
            },
            directory.path(),
        )
        .unwrap(),
    );
    let pricer = Arc::new(ModelProviderGoalUsagePricer::new(Arc::default()));
    let accounting_factory = Arc::new(
        RuntimeGoalOperationAccountingFactory::new(
            store.clone() as Arc<dyn GoalTaskRegistry>,
            tracker,
            "main",
            pricer,
        )
        .unwrap(),
    );
    let engine = Arc::new(runtime.execution_engine(accounting_factory));
    let supervisor = Arc::new(GoalExecutionSupervisor::new(engine));

    let mut started = supervisor
        .submit(
            &host_settings(&live.handle().snapshot()),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "finish the task".into(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(started.response(), GoalResponse::Started(_)));
    assert!(
        timeout(Duration::from_millis(20), parent_started.notified())
            .await
            .is_err(),
        "the admitted worker must wait until its surface delivers the start acknowledgement"
    );
    assert!(
        supervisor
            .launch_after_response(&settings_source, &mut started)
            .await
            .unwrap()
            .is_none()
    );
    parent_started.notified().await;

    let mut pause = timeout(
        Duration::from_millis(20),
        supervisor.submit(
            &host_settings(&live.handle().snapshot()),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Pause { immediate: true },
        ),
    )
    .await
    .expect("immediate pause must return before the admitted parent settles")
    .unwrap();
    assert!(matches!(
        pause.response(),
        GoalResponse::TransitionPending(zeroclaw_goal::GoalPendingAction::Pause)
    ));

    let drain_supervisor = Arc::clone(&supervisor);
    let drain_source = settings_source.clone();
    let mut draining = zeroclaw_spawn::spawn!(async move {
        drain_supervisor
            .launch_after_response(&drain_source, &mut pause)
            .await
    });
    assert!(
        timeout(Duration::from_millis(20), &mut draining)
            .await
            .is_err(),
        "post-response drain must wait for the admitted parent operation"
    );

    let mut status = timeout(
        Duration::from_millis(20),
        supervisor.submit(
            &host_settings(&live.handle().snapshot()),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Status,
        ),
    )
    .await
    .expect("draining a fenced parent must not hold the Goal command lease")
    .unwrap();
    assert!(matches!(status.response(), GoalResponse::Status(_)));
    assert!(
        supervisor
            .launch_after_response(&settings_source, &mut status)
            .await
            .unwrap()
            .is_none()
    );

    release_parent.notify_one();
    assert!(matches!(
        draining.await.unwrap().unwrap(),
        Some(GoalResponse::Paused(_))
    ));
    assert_eq!(
        verifier_calls.load(Ordering::SeqCst),
        0,
        "a pause may drain an admitted parent operation but cannot admit a verifier"
    );
}

#[tokio::test]
async fn supervisor_pause_drains_the_admitted_parent_without_starting_a_verifier() {
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let runtime = GoalRuntime::new(store.clone() as Arc<dyn GoalTaskRegistry>);
    let settings = GoalHostSettingsSource::new(
        LiveConfig::new(valid_goal_config(true)).handle(),
        42,
        "test-boot",
    )
    .unwrap();
    let ingress = matrix_ingress();
    let parent_started = Arc::new(Notify::new());
    let release_parent = Arc::new(Notify::new());
    let verifier_calls = Arc::new(AtomicUsize::new(0));
    let driver = Arc::new(PausingExecutionDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        execution_acquires: AtomicUsize::new(0),
        parent_started: Arc::clone(&parent_started),
        release_parent: Arc::clone(&release_parent),
        verifier_calls: Arc::clone(&verifier_calls),
    });
    let directory = TempDir::new().unwrap();
    let tracker = Arc::new(
        CostTracker::new(
            zeroclaw_config::schema::CostConfig {
                enabled: false,
                ..Default::default()
            },
            directory.path(),
        )
        .unwrap(),
    );
    let pricer = Arc::new(ModelProviderGoalUsagePricer::new(Arc::default()));
    let accounting_factory = Arc::new(
        RuntimeGoalOperationAccountingFactory::new(
            store.clone() as Arc<dyn GoalTaskRegistry>,
            tracker,
            "main",
            pricer,
        )
        .unwrap(),
    );
    let engine = Arc::new(runtime.execution_engine(accounting_factory));
    let supervisor = Arc::new(GoalExecutionSupervisor::new(engine));

    let mut started = supervisor
        .submit(
            &settings.snapshot().settings(),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "finish the task".into(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(started.response(), GoalResponse::Started(_)));
    assert!(
        timeout(Duration::from_millis(20), parent_started.notified())
            .await
            .is_err(),
        "the admitted worker must wait until its surface delivers the start acknowledgement"
    );
    assert!(
        supervisor
            .launch_after_response(&settings, &mut started)
            .await
            .unwrap()
            .is_none()
    );
    parent_started.notified().await;

    let mut pause = timeout(
        Duration::from_millis(20),
        supervisor.submit(
            &settings.snapshot().settings(),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Pause { immediate: true },
        ),
    )
    .await
    .expect("immediate pause must return before the admitted parent settles")
    .unwrap();
    assert!(matches!(
        pause.response(),
        GoalResponse::TransitionPending(zeroclaw_goal::GoalPendingAction::Pause)
    ));

    let drain_supervisor = Arc::clone(&supervisor);
    let drain_settings = settings.clone();
    let mut draining = zeroclaw_spawn::spawn!(async move {
        drain_supervisor
            .launch_after_response(&drain_settings, &mut pause)
            .await
    });
    assert!(
        timeout(Duration::from_millis(20), &mut draining)
            .await
            .is_err(),
        "post-response drain must wait for the admitted parent operation"
    );

    let mut status = timeout(
        Duration::from_millis(20),
        supervisor.submit(
            &settings.snapshot().settings(),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Status,
        ),
    )
    .await
    .expect("draining a fenced parent must not hold the Goal command lease")
    .unwrap();
    assert!(matches!(status.response(), GoalResponse::Status(_)));
    assert!(
        supervisor
            .launch_after_response(&settings, &mut status)
            .await
            .unwrap()
            .is_none()
    );

    release_parent.notify_one();
    assert!(matches!(
        draining.await.unwrap().unwrap(),
        Some(GoalResponse::Paused(_))
    ));
    assert_eq!(
        verifier_calls.load(Ordering::SeqCst),
        0,
        "a pause may drain an admitted parent operation but cannot admit a verifier"
    );
}

#[tokio::test]
async fn verifier_block_publishes_the_parent_request_before_goal_pause() {
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let runtime = GoalRuntime::new(store.clone() as Arc<dyn GoalTaskRegistry>);
    let live = LiveConfig::new(valid_goal_config(true));
    let settings_source = GoalHostSettingsSource::new(live.handle(), 42, "test-boot").unwrap();
    let ingress = matrix_ingress();
    let events = Arc::new(Mutex::new(Vec::new()));
    let candidates = Arc::new(Mutex::new(Vec::new()));
    let driver = Arc::new(UserInputExecutionDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        events: Arc::clone(&events),
        candidates: Arc::clone(&candidates),
    });
    let directory = TempDir::new().unwrap();
    let tracker = Arc::new(
        CostTracker::new(
            zeroclaw_config::schema::CostConfig {
                enabled: false,
                ..Default::default()
            },
            directory.path(),
        )
        .unwrap(),
    );
    let accounting_factory = Arc::new(
        RuntimeGoalOperationAccountingFactory::new(
            store.clone() as Arc<dyn GoalTaskRegistry>,
            tracker,
            "main",
            Arc::new(ModelProviderGoalUsagePricer::new(Arc::default())),
        )
        .unwrap(),
    );
    let engine = Arc::new(runtime.execution_engine(accounting_factory));
    let supervisor = GoalExecutionSupervisor::new(engine);

    let mut started = supervisor
        .submit(
            &host_settings(&live.handle().snapshot()),
            ingress.clone(),
            driver,
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "choose the appropriate option".into(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(started.response(), GoalResponse::Started(_)));
    assert!(
        supervisor
            .launch_after_response(&settings_source, &mut started)
            .await
            .unwrap()
            .is_none()
    );

    let paused = timeout(Duration::from_secs(1), async {
        loop {
            let current = store
                .current_goal_for_session(&ingress.session_key().durable_id())
                .await
                .unwrap()
                .unwrap();
            if current.status == TaskStatus::Paused {
                break current;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a validated user-input blocker must pause the Goal");

    assert_eq!(paused.status, TaskStatus::Paused);
    assert_eq!(
        candidates.lock().unwrap().as_slice(),
        &["Which option should I use?".to_owned()]
    );
    assert_eq!(
        events.lock().unwrap().as_slice(),
        &["parent", "candidate", "verifier", "paused"]
    );
}

#[tokio::test]
async fn supervisor_pauses_without_starting_when_the_surface_cannot_acknowledge() {
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let runtime = GoalRuntime::new(store.clone() as Arc<dyn GoalTaskRegistry>);
    let live = LiveConfig::new(valid_goal_config(true));
    let ingress = matrix_ingress();
    let parent_started = Arc::new(Notify::new());
    let release_parent = Arc::new(Notify::new());
    let verifier_calls = Arc::new(AtomicUsize::new(0));
    let driver = Arc::new(PausingExecutionDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        execution_acquires: AtomicUsize::new(0),
        parent_started: Arc::clone(&parent_started),
        release_parent,
        verifier_calls: Arc::clone(&verifier_calls),
    });
    let directory = TempDir::new().unwrap();
    let tracker = Arc::new(
        CostTracker::new(
            zeroclaw_config::schema::CostConfig {
                enabled: false,
                ..Default::default()
            },
            directory.path(),
        )
        .unwrap(),
    );
    let accounting_factory = Arc::new(
        RuntimeGoalOperationAccountingFactory::new(
            store.clone() as Arc<dyn GoalTaskRegistry>,
            tracker,
            "main",
            Arc::new(ModelProviderGoalUsagePricer::new(Arc::default())),
        )
        .unwrap(),
    );
    let supervisor =
        GoalExecutionSupervisor::new(Arc::new(runtime.execution_engine(accounting_factory)));

    let mut started = supervisor
        .submit(
            &host_settings(&live.handle().snapshot()),
            ingress.clone(),
            driver,
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "finish the task".into(),
            },
        )
        .await
        .unwrap();
    let task_id = match started.response() {
        GoalResponse::Started(projection) => projection.task_id.clone(),
        response => panic!("expected start response, got {response:?}"),
    };
    supervisor
        .pause_before_launch(&mut started, GoalPauseReason::ExternalDependency)
        .await
        .unwrap();

    assert!(
        timeout(Duration::from_millis(20), parent_started.notified())
            .await
            .is_err(),
        "a Goal whose lifecycle acknowledgement was not delivered must not start"
    );
    let task = store
        .current_goal_for_session(&ingress.session_key().durable_id())
        .await
        .unwrap()
        .unwrap();
    let goal = store.get_goal_task(&task_id).await.unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::Paused);
    assert_eq!(goal.pause_reason, Some(GoalPauseReason::ExternalDependency));
    assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
    assert!(goal.pending_call_id.is_none());
    assert_eq!(verifier_calls.load(Ordering::SeqCst), 0);
}

async fn assert_launch_rebind_failure_outcome(cancel_before_launch: bool) {
    for ingress in [matrix_ingress(), zerocode_ingress("main")] {
        let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
        let runtime = GoalRuntime::new(store.clone() as Arc<dyn GoalTaskRegistry>);
        let live = LiveConfig::new(valid_goal_config(true));
        let settings_source = GoalHostSettingsSource::new(live.handle(), 42, "test-boot").unwrap();
        let directory = TempDir::new().unwrap();
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig {
                    enabled: false,
                    ..Default::default()
                },
                directory.path(),
            )
            .unwrap(),
        );
        let accounting_factory = Arc::new(
            RuntimeGoalOperationAccountingFactory::new(
                store.clone() as Arc<dyn GoalTaskRegistry>,
                tracker,
                "main",
                Arc::new(ModelProviderGoalUsagePricer::new(Arc::default())),
            )
            .unwrap(),
        );
        let supervisor =
            GoalExecutionSupervisor::new(Arc::new(runtime.execution_engine(accounting_factory)));
        let inner = recording_driver(&ingress);
        let driver = Arc::new(LaunchRebindFailureDriver {
            inner: Arc::clone(&inner),
            refuse_bind: AtomicBool::new(false),
            notices: Arc::new(Mutex::new(Vec::new())),
            parent_calls: Arc::new(AtomicUsize::new(0)),
        });
        let mut started = supervisor
            .submit(
                &host_settings(&live.handle().snapshot()),
                ingress.clone(),
                driver.clone(),
                GoalCommand::Start {
                    paused: false,
                    budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                    objective: "finish the admitted task".into(),
                },
            )
            .await
            .unwrap();
        let task_id = match started.response() {
            GoalResponse::Started(projection) => projection.task_id.clone(),
            response => panic!("expected start response, got {response:?}"),
        };
        if cancel_before_launch {
            let cancelled = supervisor
                .submit(
                    &host_settings(&live.handle().snapshot()),
                    ingress.clone(),
                    recording_driver(&ingress),
                    GoalCommand::Cancel,
                )
                .await
                .unwrap();
            assert!(matches!(cancelled.response(), GoalResponse::Cancelled(_)));
        }
        driver.refuse_bind.store(true, Ordering::SeqCst);
        let error = supervisor
            .launch_after_response(&settings_source, &mut started)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("session binding revoked after acknowledgement"),
            "the original bind error must be retained: {error:#}"
        );
        let session_id = ingress.session_key().durable_id();
        let current = store
            .current_goal_for_session(&session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.id, task_id);
        let expected_status = if cancel_before_launch {
            TaskStatus::Cancelled
        } else {
            TaskStatus::Failed
        };
        assert_eq!(current.status, expected_status);
        let reason = store
            .terminal_reason_for_session_goal(&task_id, &session_id)
            .await
            .unwrap();
        if !cancel_before_launch {
            assert_eq!(reason.as_deref(), Some("executor_start_failed"));
        } else {
            assert_ne!(reason.as_deref(), Some("executor_start_failed"));
        }
        let expected_notices = if cancel_before_launch {
            Vec::new()
        } else {
            vec![zeroclaw_goal::GoalExecutionNotice::Failed(
                zeroclaw_goal::GoalFailureReason::ExecutorStartFailed,
            )]
        };
        assert_eq!(*driver.notices.lock().unwrap(), expected_notices);
        assert_eq!(
            inner.execution_acquires.load(Ordering::SeqCst),
            usize::from(!cancel_before_launch),
            "only failure-notice delivery may acquire a lease"
        );
        assert_eq!(driver.parent_calls.load(Ordering::SeqCst), 0);
        assert!(
            supervisor
                .launch_after_response(&settings_source, &mut started)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(*driver.notices.lock().unwrap(), expected_notices);
    }
}

#[tokio::test]
async fn launch_rebind_failure_settles_the_admitted_goal_before_returning() {
    assert_launch_rebind_failure_outcome(false).await;
}

fn inject_projection_failure(connection: &rusqlite::Connection, resume: bool, cancelled: bool) {
    // Corrupt only the projection payload after the real transition.
    // Neither injection substitutes the registry or introduces an await.
    let transition = if cancelled {
        "UPDATE tasks SET status = 'cancelled', execution_epoch = execution_epoch + 1,
             finished_at = 'fixture-finished', error = 'fixture-cancelled'
             WHERE id = NEW.task_id;"
    } else {
        ""
    };
    let trigger = if resume {
        format!(
            "CREATE TRIGGER fail_projection AFTER UPDATE OF pause_reason ON goal_tasks
             WHEN NEW.pause_reason IS NULL
             BEGIN UPDATE goal_tasks SET blockers_json = 'invalid-json'
                   WHERE task_id = NEW.task_id; {transition} END;"
        )
    } else {
        format!(
            "CREATE TRIGGER fail_projection AFTER INSERT ON goal_tasks
             BEGIN UPDATE goal_tasks SET blockers_json = 'invalid-json'
                   WHERE task_id = NEW.task_id; {transition} END;"
        )
    };
    connection.execute_batch(&trigger).unwrap();
}

async fn assert_post_commit_projection_failure_is_settled(resume: bool, cancelled: bool) {
    for ingress in [matrix_ingress(), zerocode_ingress("main")] {
        let directory = TempDir::new().unwrap();
        let store = Arc::new(SqliteTaskStore::new(directory.path()).unwrap());
        let runtime = GoalRuntime::new(store.clone() as Arc<dyn GoalTaskRegistry>);
        let live = LiveConfig::new(valid_goal_config(true));
        let session_id = ingress.session_key().durable_id();
        let driver = recording_driver(&ingress);
        let start = GoalCommand::Start {
            paused: false,
            budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
            objective: "finish the bounded task".into(),
        };
        if resume {
            let initial = runtime
                .submit(
                    &host_settings(&live.handle().snapshot()),
                    ingress.clone(),
                    driver.clone(),
                    start.clone(),
                )
                .await
                .unwrap();
            let GoalResponse::Started(projection) = initial.response() else {
                panic!("expected initial start");
            };
            assert_eq!(
                store
                    .pause_session_goal(
                        &projection.task_id,
                        &session_id,
                        projection.execution_epoch,
                        GoalPauseState {
                            reason: GoalPauseReason::OperatorPaused,
                            description: Some("operator pause".into()),
                            blockers: Vec::new(),
                        },
                    )
                    .await
                    .unwrap(),
                GoalTransitionResult::Applied
            );
        }
        let connection =
            rusqlite::Connection::open(directory.path().join("control_plane.db")).unwrap();
        inject_projection_failure(&connection, resume, cancelled);
        let command = if resume {
            GoalCommand::Resume { response: None }
        } else {
            start
        };
        let snapshot = live.handle().snapshot();
        let settings = host_settings(&snapshot);
        let mut submission =
            Box::pin(runtime.submit(&settings, ingress.clone(), driver.clone(), command));
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let std::task::Poll::Ready(result) =
            std::future::Future::poll(submission.as_mut(), &mut context)
        else {
            panic!("SQLite admission and projection must settle within one poll");
        };
        let error = result
            .err()
            .expect("post-commit projection must report its original read error");
        assert!(format!("{error:#}").contains("get goal task"));
        let current = store
            .current_goal_for_session(&session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            current.status,
            if cancelled {
                TaskStatus::Cancelled
            } else {
                TaskStatus::Failed
            },
            "post-commit projection error must not leave an unowned running epoch"
        );
        assert_eq!(current.execution_epoch, if resume { 4 } else { 2 });
        assert_eq!(
            store
                .terminal_reason_for_session_goal(&current.id, &session_id)
                .await
                .unwrap()
                .as_deref(),
            Some(if cancelled {
                "fixture-cancelled"
            } else {
                "executor_start_failed"
            })
        );
        assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn start_hands_off_the_same_epoch_when_projection_observes_updated_limits() {
    use zeroclaw_commands::goal::{GoalBudgetLimits, GoalBudgetSelection};

    let directory = TempDir::new().unwrap();
    let store = Arc::new(SqliteTaskStore::new(directory.path()).unwrap());
    let runtime = GoalRuntime::new(store as Arc<dyn GoalTaskRegistry>);
    let connection = rusqlite::Connection::open(directory.path().join("control_plane.db")).unwrap();
    // Deterministically change the limits visible to projection without
    // changing the committed lifecycle or execution epoch.
    connection
        .execute_batch(
            "CREATE TRIGGER update_start_limits AFTER INSERT ON goal_tasks
             BEGIN UPDATE goal_tasks SET effective_token_limit = 200
                   WHERE task_id = NEW.task_id; END;",
        )
        .unwrap();
    let config = valid_goal_config(true);
    let settings = host_settings(&config);
    let ingress = matrix_ingress();
    let driver = recording_driver(&ingress);
    let (response, request) = runtime
        .submit(
            &settings,
            ingress,
            driver,
            GoalCommand::Start {
                paused: false,
                budget: GoalBudgetSelection::Limits(GoalBudgetLimits {
                    token_limit: Some(100),
                    cost_limit_usd: None,
                }),
                objective: "finish the bounded task".into(),
            },
        )
        .await
        .unwrap()
        .into_parts();
    let GoalResponse::Started(projection) = response else {
        panic!("a limit update must not suppress a committed start");
    };
    assert_eq!(projection.token_limit, Some(200));
    let request = request.expect("the running epoch must retain its execution handoff");
    assert_eq!(request.scope().task_id(), projection.task_id);
    assert_eq!(request.scope().execution_epoch(), 1);
}

#[tokio::test]
async fn start_projection_failure_settles_the_committed_epoch() {
    assert_post_commit_projection_failure_is_settled(false, false).await;
}

fn unlaunched_sqlite_supervisor(
    store: Arc<SqliteTaskStore>,
    directory: &std::path::Path,
) -> (GoalExecutionSupervisor, Arc<CostTracker>) {
    let registry = store as Arc<dyn GoalTaskRegistry>;
    let runtime = GoalRuntime::new(Arc::clone(&registry));
    let tracker = Arc::new(
        CostTracker::new(
            zeroclaw_config::schema::CostConfig {
                enabled: false,
                ..Default::default()
            },
            directory,
        )
        .unwrap(),
    );
    let factory = Arc::new(
        RuntimeGoalOperationAccountingFactory::new(
            registry,
            Arc::clone(&tracker),
            "main",
            Arc::new(ModelProviderGoalUsagePricer::new(Arc::default())),
        )
        .unwrap(),
    );
    (
        GoalExecutionSupervisor::new(Arc::new(runtime.execution_engine(factory))),
        tracker,
    )
}

#[tokio::test]
async fn unlaunched_pause_write_failure_retains_ownership_until_explicit_retry() {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(SqliteTaskStore::new(directory.path()).unwrap());
    let (supervisor, tracker) = unlaunched_sqlite_supervisor(Arc::clone(&store), directory.path());
    let ingress = matrix_ingress();
    let driver = recording_driver(&ingress);
    let config = valid_goal_config(true);
    let submission = supervisor
        .submit(
            &host_settings(&config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "finish the bounded fixture task".into(),
            },
        )
        .await
        .unwrap();
    let GoalResponse::Started(projection) = submission.response() else {
        panic!("expected an admitted fixture epoch");
    };
    let scope = GoalExecutionScope::new(
        &projection.task_id,
        ingress.session_key().durable_id(),
        projection.execution_epoch,
    )
    .unwrap();
    let connection = rusqlite::Connection::open(directory.path().join("control_plane.db")).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_unlaunched_pause BEFORE UPDATE OF status ON tasks
             WHEN NEW.status = 'paused'
             BEGIN SELECT RAISE(ABORT, 'fixture unlaunched pause write failure'); END;",
        )
        .unwrap();
    drop(submission);

    let error = supervisor.pause_for_restart().await.unwrap_err();
    assert!(format!("{error:#}").contains("fixture unlaunched pause write failure"));
    let current = store
        .current_goal_for_session(scope.session_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.status, TaskStatus::Running);
    assert_eq!(current.execution_epoch, scope.execution_epoch());
    assert!(supervisor.owns_scope(&scope).await);
    assert!(!supervisor.try_retire().await);
    let goal = store.get_goal_task(scope.task_id()).await.unwrap().unwrap();
    assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
    assert!(goal.pending_call_id.is_none());
    assert!(goal.pending_call_epoch.is_none());
    assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);

    connection
        .execute_batch("DROP TRIGGER reject_unlaunched_pause;")
        .unwrap();
    let retained_error = supervisor.pause_for_restart().await.unwrap_err();
    assert!(format!("{retained_error:#}").contains("fixture unlaunched pause write failure"));
    let current = store
        .current_goal_for_session(scope.session_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.status, TaskStatus::Paused);
    assert_eq!(current.execution_epoch, scope.execution_epoch() + 1);
    assert_eq!(
        store
            .get_goal_task(scope.task_id())
            .await
            .unwrap()
            .unwrap()
            .pause_reason,
        Some(GoalPauseReason::DaemonRestart)
    );
    assert!(!supervisor.owns_scope(&scope).await);
    assert!(supervisor.try_retire().await);
    assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);
    assert_eq!(
        tracker.get_usage_totals_for_task(scope.task_id()).unwrap(),
        (0, 0.0)
    );
}

#[tokio::test]
async fn supervised_projection_and_finish_failure_keep_the_committed_epoch_owned() {
    for resume in [false, true] {
        let directory = TempDir::new().unwrap();
        let store = Arc::new(SqliteTaskStore::new(directory.path()).unwrap());
        let (supervisor, tracker) =
            unlaunched_sqlite_supervisor(Arc::clone(&store), directory.path());
        let ingress = matrix_ingress();
        let session_id = ingress.session_key().durable_id();
        let driver = recording_driver(&ingress);
        let config = valid_goal_config(true);
        let start = GoalCommand::Start {
            paused: false,
            budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
            objective: "finish the supervised fixture task".into(),
        };
        if resume {
            let mut initial = supervisor
                .submit(
                    &host_settings(&config),
                    ingress.clone(),
                    driver.clone(),
                    start.clone(),
                )
                .await
                .unwrap();
            supervisor
                .pause_before_launch(&mut initial, GoalPauseReason::OperatorPaused)
                .await
                .unwrap();
            drop(initial);
        }
        let connection =
            rusqlite::Connection::open(directory.path().join("control_plane.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER reject_projection_finish BEFORE UPDATE OF status ON tasks
             WHEN NEW.status = 'failed'
             BEGIN SELECT RAISE(ABORT, 'fixture projection cleanup write failure'); END;",
            )
            .unwrap();
        connection.execute_batch(if resume {
            "CREATE TRIGGER corrupt_owned_projection AFTER UPDATE OF pause_reason ON goal_tasks
             WHEN NEW.pause_reason IS NULL
             BEGIN UPDATE goal_tasks SET blockers_json = 'invalid-json' WHERE task_id = NEW.task_id; END;"
        } else {
            "CREATE TRIGGER corrupt_owned_projection AFTER INSERT ON goal_tasks
             BEGIN UPDATE goal_tasks SET blockers_json = 'invalid-json' WHERE task_id = NEW.task_id; END;"
        }).unwrap();
        let command = if resume {
            GoalCommand::Resume { response: None }
        } else {
            start
        };
        let error = supervisor
            .submit(
                &host_settings(&config),
                ingress.clone(),
                driver.clone(),
                command,
            )
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("get goal task"), "{error:#}");
        assert!(
            format!("{error:#}").contains("fixture projection cleanup write failure"),
            "{error:#}"
        );
        assert!(
            error.chain().any(|cause| matches!(
                cause.downcast_ref::<rusqlite::Error>(),
                Some(rusqlite::Error::FromSqlConversionFailure(..))
            )),
            "original projection type must survive: {error:#}"
        );
        let current = store
            .current_goal_for_session(&session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.status, TaskStatus::Running);
        assert_eq!(current.execution_epoch, if resume { 3 } else { 1 });
        let scope =
            GoalExecutionScope::new(&current.id, &session_id, current.execution_epoch).unwrap();
        assert!(supervisor.owns_scope(&scope).await);
        assert!(!supervisor.try_retire().await);
        assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);

        connection
            .execute_batch(
                "DROP TRIGGER corrupt_owned_projection;
             DROP TRIGGER reject_projection_finish;
             UPDATE goal_tasks SET blockers_json = '[]';",
            )
            .unwrap();
        let retained_error = supervisor.pause_for_restart().await.unwrap_err();
        assert!(
            format!("{retained_error:#}").contains("get goal task"),
            "{retained_error:#}"
        );
        assert!(
            retained_error.chain().any(|cause| matches!(
                cause.downcast_ref::<rusqlite::Error>(),
                Some(rusqlite::Error::FromSqlConversionFailure(..))
            )),
            "retained projection type must survive: {retained_error:#}"
        );
        let current = store
            .current_goal_for_session(&session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.status, TaskStatus::Failed);
        assert_eq!(current.execution_epoch, scope.execution_epoch() + 1);
        assert_eq!(
            store
                .terminal_reason_for_session_goal(&current.id, &session_id)
                .await
                .unwrap()
                .as_deref(),
            Some("executor_start_failed")
        );
        let goal = store.get_goal_task(&current.id).await.unwrap().unwrap();
        assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
        assert!(goal.pending_call_id.is_none());
        assert!(goal.pending_call_epoch.is_none());
        assert!(!supervisor.owns_scope(&scope).await);
        assert!(supervisor.try_retire().await);
        assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);
        assert_eq!(
            tracker.get_usage_totals_for_task(scope.task_id()).unwrap(),
            (0, 0.0)
        );
    }
}

#[tokio::test]
async fn unlaunched_saturated_epoch_finishes_without_overflow_or_model_work() {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(SqliteTaskStore::new(directory.path()).unwrap());
    let (supervisor, tracker) = unlaunched_sqlite_supervisor(Arc::clone(&store), directory.path());
    let ingress = matrix_ingress();
    let session_id = ingress.session_key().durable_id();
    let driver = recording_driver(&ingress);
    let config = valid_goal_config(true);
    let mut initial = supervisor
        .submit(
            &host_settings(&config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "finish the saturated fixture task".into(),
            },
        )
        .await
        .unwrap();
    supervisor
        .pause_before_launch(&mut initial, GoalPauseReason::OperatorPaused)
        .await
        .unwrap();
    drop(initial);
    let connection = rusqlite::Connection::open(directory.path().join("control_plane.db")).unwrap();
    connection
        .execute(
            "UPDATE tasks SET execution_epoch = ?1 WHERE session_id = ?2",
            rusqlite::params![i64::MAX - 1, &session_id],
        )
        .unwrap();
    let resumed = supervisor
        .submit(
            &host_settings(&config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Resume { response: None },
        )
        .await
        .unwrap();
    let GoalResponse::Resumed(projection) = resumed.response() else {
        panic!("expected saturated admitted epoch");
    };
    assert_eq!(projection.execution_epoch, i64::MAX);
    let scope = GoalExecutionScope::new(&projection.task_id, &session_id, i64::MAX).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_saturated_cleanup BEFORE UPDATE OF status ON tasks
         WHEN OLD.execution_epoch = 9223372036854775807 AND NEW.status = 'failed'
         BEGIN SELECT RAISE(ABORT, 'fixture saturated cleanup write failure'); END;",
        )
        .unwrap();
    drop(resumed);
    let write_error = supervisor.pause_for_restart().await.unwrap_err();
    assert!(
        format!("{write_error:#}").contains("fixture saturated cleanup write failure"),
        "{write_error:#}"
    );
    let pending = store
        .current_goal_for_session(&session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending.status, TaskStatus::Running);
    assert_eq!(pending.execution_epoch, i64::MAX);
    assert!(supervisor.owns_scope(&scope).await);
    assert!(!supervisor.try_retire().await);
    connection
        .execute_batch("DROP TRIGGER reject_saturated_cleanup;")
        .unwrap();
    let retained_error = supervisor.pause_for_restart().await.unwrap_err();
    assert!(
        format!("{retained_error:#}").contains("fixture saturated cleanup write failure"),
        "{retained_error:#}"
    );
    let current = store
        .current_goal_for_session(&session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.id, scope.task_id());
    assert_eq!(current.status, TaskStatus::Failed);
    assert_eq!(current.execution_epoch, i64::MAX);
    assert_eq!(
        store
            .terminal_reason_for_session_goal(&current.id, &session_id)
            .await
            .unwrap()
            .as_deref(),
        Some("executor_start_failed")
    );
    assert!(!supervisor.owns_scope(&scope).await);
    assert!(supervisor.try_retire().await);
    assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);
    assert_eq!(
        tracker.get_usage_totals_for_task(scope.task_id()).unwrap(),
        (0, 0.0)
    );
}

#[tokio::test]
async fn resume_projection_failure_settles_the_committed_epoch() {
    assert_post_commit_projection_failure_is_settled(true, false).await;
}

#[tokio::test]
async fn projection_failure_preserves_a_competing_cancellation() {
    assert_post_commit_projection_failure_is_settled(false, true).await;
    assert_post_commit_projection_failure_is_settled(true, true).await;
}

#[tokio::test]
async fn launch_rebind_failure_preserves_a_competing_cancellation() {
    assert_launch_rebind_failure_outcome(true).await;
}

#[tokio::test]
async fn daemon_restart_fences_goal_until_explicit_resume_in_the_next_generation() {
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let runtime = GoalRuntime::new(store.clone() as Arc<dyn GoalTaskRegistry>);
    let live = LiveConfig::new(valid_goal_config(true));
    let settings_source = GoalHostSettingsSource::new(live.handle(), 42, "test-boot").unwrap();
    let ingress = matrix_ingress();
    let parent_started = Arc::new(Notify::new());
    let release_parent = Arc::new(Notify::new());
    let verifier_calls = Arc::new(AtomicUsize::new(0));
    let driver = Arc::new(PausingExecutionDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        execution_acquires: AtomicUsize::new(0),
        parent_started: Arc::clone(&parent_started),
        release_parent: Arc::clone(&release_parent),
        verifier_calls: Arc::clone(&verifier_calls),
    });
    let directory = TempDir::new().unwrap();
    let tracker = Arc::new(
        CostTracker::new(
            zeroclaw_config::schema::CostConfig {
                enabled: false,
                ..Default::default()
            },
            directory.path(),
        )
        .unwrap(),
    );
    let pricer = Arc::new(ModelProviderGoalUsagePricer::new(Arc::default()));
    let accounting_factory = Arc::new(
        RuntimeGoalOperationAccountingFactory::new(
            store.clone() as Arc<dyn GoalTaskRegistry>,
            tracker,
            "main",
            pricer,
        )
        .unwrap(),
    );
    let engine = Arc::new(runtime.execution_engine(accounting_factory));
    let coordinator = Arc::new(GoalExecutionRestartCoordinator::new());
    let supervisor = coordinator
        .new_supervisor(Arc::clone(&engine), settings_source.clone())
        .await;

    let mut started = supervisor
        .submit(
            &settings_source.snapshot().settings(),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "finish the task".into(),
            },
        )
        .await
        .unwrap();
    let task_id = match started.response() {
        GoalResponse::Started(projection) => projection.task_id.clone(),
        response => panic!("expected start response, got {response:?}"),
    };
    assert!(
        supervisor
            .launch_after_response(&settings_source, &mut started)
            .await
            .unwrap()
            .is_none()
    );
    parent_started.notified().await;

    let restarting = Arc::clone(&coordinator);
    let mut quiesce = zeroclaw_spawn::spawn!(async move { restarting.quiesce_for_restart().await });
    let paused_task = timeout(Duration::from_secs(1), async {
        loop {
            let current = store
                .current_goal_for_session(&ingress.session_key().durable_id())
                .await
                .unwrap()
                .unwrap();
            if current.status == TaskStatus::Paused {
                break current;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("restart must durably fence the active Goal");
    assert_eq!(paused_task.id, task_id);
    let goal = store.get_goal_task(&task_id).await.unwrap().unwrap();
    assert_eq!(goal.pause_reason, Some(GoalPauseReason::DaemonRestart));
    assert_eq!(verifier_calls.load(Ordering::SeqCst), 0);
    assert!(
        timeout(Duration::from_millis(20), &mut quiesce)
            .await
            .is_err(),
        "restart must drain the already-admitted parent operation"
    );

    release_parent.notify_one();
    quiesce.await.unwrap().unwrap();
    assert_eq!(
        store
            .current_goal_for_session(&ingress.session_key().durable_id())
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Paused,
        "restart quiescence must not auto-resume the Goal"
    );

    let rejected_resume = supervisor
        .submit(
            &settings_source.snapshot().settings(),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Resume { response: None },
        )
        .await;
    assert!(
        rejected_resume.is_err(),
        "the retiring generation must not admit a Goal resume"
    );

    coordinator.reopen_for_generation().await;
    let retired_resume = supervisor
        .submit(
            &settings_source.snapshot().settings(),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Resume { response: None },
        )
        .await;
    assert!(
        retired_resume
            .err()
            .is_some_and(|error| error.is::<zeroclaw_goal::GoalSupervisorRetired>())
    );
    // The next generation owns a new host supervisor.
    let supervisor = coordinator
        .new_supervisor(Arc::clone(&engine), settings_source.clone())
        .await;
    let mut resumed = supervisor
        .submit(
            &settings_source.snapshot().settings(),
            ingress.clone(),
            driver,
            GoalCommand::Resume { response: None },
        )
        .await
        .unwrap();
    assert!(matches!(resumed.response(), GoalResponse::Resumed(_)));
    assert!(
        supervisor
            .launch_after_response(&settings_source, &mut resumed)
            .await
            .unwrap()
            .is_none()
    );
    parent_started.notified().await;
    release_parent.notify_one();
    let completed = timeout(Duration::from_secs(1), async {
        loop {
            let current = store
                .current_goal_for_session(&ingress.session_key().durable_id())
                .await
                .unwrap()
                .unwrap();
            if current.status.is_terminal() {
                break current;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("explicit resume must execute in the next generation");
    assert_eq!(
        completed.status,
        TaskStatus::Completed,
        "resumed Goal terminal record: {completed:?}"
    );
    assert_eq!(verifier_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn live_policy_generation_rejects_stale_start_and_resume_before_store_admission() {
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let runtime = GoalRuntime::new(store.clone() as Arc<dyn GoalTaskRegistry>);
    let directory = TempDir::new().unwrap();
    let tracker = Arc::new(
        CostTracker::new(
            zeroclaw_config::schema::CostConfig {
                enabled: false,
                ..Default::default()
            },
            directory.path(),
        )
        .unwrap(),
    );
    let factory = Arc::new(
        RuntimeGoalOperationAccountingFactory::new(
            store.clone() as Arc<dyn GoalTaskRegistry>,
            tracker,
            "main",
            Arc::new(ModelProviderGoalUsagePricer::new(Arc::default())),
        )
        .unwrap(),
    );
    let live = LiveConfig::new(valid_goal_config(true));
    let source = GoalHostSettingsSource::new(live.handle(), 42, "test-boot").unwrap();
    let coordinator = GoalExecutionRestartCoordinator::new();
    let supervisor = coordinator
        .new_supervisor(Arc::new(runtime.execution_engine(factory)), source.clone())
        .await;
    let ingress = matrix_ingress();
    let driver = recording_driver(&ingress);
    let stale = source.snapshot();
    live.publish(live.next_revision().unwrap(), valid_goal_config(true))
        .unwrap();
    let start = GoalCommand::Start {
        paused: false,
        budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
        objective: "finish the bounded repair".into(),
    };
    for command in [start.clone(), GoalCommand::Resume { response: None }] {
        let error = supervisor
            .submit(&stale.settings(), ingress.clone(), driver.clone(), command)
            .await
            .expect_err("stale policy must be rejected before durable admission");
        assert_eq!(
            error.to_string(),
            "Goal policy changed while this command was being admitted; retry the command"
        );
        assert!(
            store
                .current_goal_for_session(&ingress.session_key().durable_id())
                .await
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(driver.binds.load(Ordering::SeqCst), 0);
    let unstamped_config = valid_goal_config(true);
    assert!(
        supervisor
            .submit(
                &host_settings(&unstamped_config),
                ingress.clone(),
                driver.clone(),
                start.clone()
            )
            .await
            .is_err()
    );
    for command in [
        GoalCommand::Pause { immediate: false },
        GoalCommand::Cancel,
        GoalCommand::Status,
        GoalCommand::Help,
        GoalCommand::Budget,
    ] {
        supervisor
            .submit(
                &source.snapshot().settings(),
                ingress.clone(),
                driver.clone(),
                command,
            )
            .await
            .unwrap();
    }

    for _ in 0..2 {
        let snapshot = source.snapshot();
        let settings = snapshot.settings();
        let admitted = supervisor
            .submit(&settings, ingress.clone(), driver.clone(), start.clone())
            .await
            .unwrap();
        assert!(matches!(admitted.response(), GoalResponse::Started(_)));
        // No provider work is needed to prove command admission. Cancel the
        // newly created epoch before launching, retaining ordinary cleanup.
        let cancelled = supervisor
            .submit(
                &settings,
                ingress.clone(),
                driver.clone(),
                GoalCommand::Cancel,
            )
            .await
            .unwrap();
        assert!(matches!(cancelled.response(), GoalResponse::Cancelled(_)));
        drop(admitted);
    }
    assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn revoked_target_drain_preserves_other_workers_and_continues_after_read_failure() {
    timeout(Duration::from_secs(5), async {
        let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
        let registry = Arc::new(FinishFaultRegistry::new(
            store.clone(),
            "unused-finish-fault",
            None,
            None,
        ));
        let runtime = GoalRuntime::new(registry.clone() as Arc<dyn GoalTaskRegistry>);
        let directory = TempDir::new().unwrap();
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig {
                    enabled: false,
                    ..Default::default()
                },
                directory.path(),
            )
            .unwrap(),
        );
        let factory = Arc::new(
            RuntimeGoalOperationAccountingFactory::new(
                registry.clone() as Arc<dyn GoalTaskRegistry>,
                tracker,
                "main",
                Arc::new(ModelProviderGoalUsagePricer::new(Arc::default())),
            )
            .unwrap(),
        );
        let engine = Arc::new(runtime.execution_engine(factory));
        let coordinator = Arc::new(GoalExecutionRestartCoordinator::new());
        let live = LiveConfig::new(valid_goal_config(true));
        let source = GoalHostSettingsSource::new(live.handle(), 42, "test-boot").unwrap();
        let mut workers = Vec::new();
        for session in ["drain-first", "drain-second", "drain-unaffected"] {
            let ingress = GoalIngressContext::trusted(
                GoalSessionKey::zero_code(session).unwrap(),
                "main",
                format!("zerocode:{session}"),
                GoalIngressPrincipal::ZeroCode {
                    tui_id: "test-connection".into(),
                },
            )
            .unwrap();
            let parent_started = Arc::new(Notify::new());
            let release_parent = Arc::new(Notify::new());
            let verifier_calls = Arc::new(AtomicUsize::new(0));
            let driver = Arc::new(PausingExecutionDriver {
                binding: GoalSessionBinding::new(ingress.session_key().clone()),
                execution_acquires: AtomicUsize::new(0),
                parent_started: parent_started.clone(),
                release_parent: release_parent.clone(),
                verifier_calls: verifier_calls.clone(),
            });
            let supervisor = coordinator
                .new_supervisor(engine.clone(), source.clone())
                .await;
            let mut started = supervisor
                .submit(
                    &source.snapshot().settings(),
                    ingress.clone(),
                    driver,
                    GoalCommand::Start {
                        paused: false,
                        budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                        objective: "finish the bounded repair".into(),
                    },
                )
                .await
                .unwrap();
            assert!(matches!(started.response(), GoalResponse::Started(_)));
            supervisor
                .launch_after_response(&source, &mut started)
                .await
                .unwrap();
            parent_started.notified().await;
            let current = store
                .current_goal_for_session(&ingress.session_key().durable_id())
                .await
                .unwrap()
                .unwrap();
            let target = GoalPolicyTarget {
                task_id: current.id,
                session_id: ingress.session_key().durable_id(),
                execution_epoch: current.execution_epoch,
            };
            let scope = GoalExecutionScope::new(
                target.task_id.clone(),
                target.session_id.clone(),
                target.execution_epoch,
            )
            .unwrap();
            workers.push((supervisor, target, scope, release_parent, verifier_calls));
        }
        let targets = vec![workers[0].1.clone(), workers[1].1.clone()];
        assert_eq!(
            store.cancel_policy_targets(&targets).await.unwrap(),
            GoalTransitionResult::Applied
        );
        *registry.failing_read_session.lock().unwrap() = Some(targets[0].session_id.clone());

        // A session match alone cannot drain a different epoch.
        let mut stale_target = workers[2].1.clone();
        stale_target.execution_epoch += 1;
        let mut drain_targets = targets.clone();
        drain_targets.push(stale_target);
        let stopping = coordinator.clone();
        let mut draining = ::zeroclaw_spawn::spawn!(async move {
            stopping.stop_revoked_in_place(&drain_targets).await
        });
        assert!(
            timeout(Duration::from_millis(20), &mut draining)
                .await
                .is_err(),
            "a first-target error must not skip the still-admitted second target"
        );
        assert_eq!(registry.read_failures.load(Ordering::SeqCst), 1);
        assert!(workers[1].0.owns_scope(&workers[1].2).await);
        // The fence surfaces target 0's read failure only after its admitted operation settles.
        workers[0].3.notify_one();
        workers[1].3.notify_one();
        let error = draining.await.unwrap().unwrap_err();
        assert!(
            error
                .downcast_ref::<OriginalCurrentGoalReadFailure>()
                .is_some()
        );
        assert!(!workers[1].0.owns_scope(&workers[1].2).await);
        assert!(workers[0].0.owns_scope(&workers[0].2).await);
        assert!(workers[2].0.owns_scope(&workers[2].2).await);
        let unaffected = store
            .current_goal_for_session(&workers[2].1.session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unaffected.status, TaskStatus::Running);
        assert_eq!(unaffected.execution_epoch, workers[2].1.execution_epoch);

        coordinator.stop_revoked_in_place(&targets).await.unwrap();
        assert!(!workers[0].0.owns_scope(&workers[0].2).await);
        for target in &targets {
            let task = store
                .current_goal_for_session(&target.session_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(task.status, TaskStatus::Cancelled);
            assert_eq!(task.execution_epoch, target.execution_epoch + 1);
        }
        assert_eq!(
            store
                .cancel_policy_targets(&[workers[2].1.clone()])
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        workers[2].3.notify_one();
        coordinator
            .stop_revoked_in_place(&[workers[2].1.clone()])
            .await
            .unwrap();
        assert!(!workers[2].0.owns_scope(&workers[2].2).await);
        assert!(
            workers
                .iter()
                .all(|worker| worker.4.load(Ordering::SeqCst) == 0)
        );
        assert_eq!(registry.read_failures.load(Ordering::SeqCst), 1);
        assert_eq!(registry.fault_counts().0, 0);
    })
    .await
    .expect("all target drains must settle without blocking unrelated workers");
}

#[tokio::test]
async fn supervisor_external_cancel_pauses_before_the_admitted_parent_settles() {
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let runtime = GoalRuntime::new(store.clone() as Arc<dyn GoalTaskRegistry>);
    let live = LiveConfig::new(valid_goal_config(true));
    let source = GoalHostSettingsSource::new(live.handle(), 42, "test-boot").unwrap();
    let ingress = matrix_ingress();
    let parent_started = Arc::new(Notify::new());
    let release_parent = Arc::new(Notify::new());
    let verifier_calls = Arc::new(AtomicUsize::new(0));
    let driver = Arc::new(PausingExecutionDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        execution_acquires: AtomicUsize::new(0),
        parent_started: Arc::clone(&parent_started),
        release_parent: Arc::clone(&release_parent),
        verifier_calls: Arc::clone(&verifier_calls),
    });
    let directory = TempDir::new().unwrap();
    let tracker = Arc::new(
        CostTracker::new(
            zeroclaw_config::schema::CostConfig {
                enabled: false,
                ..Default::default()
            },
            directory.path(),
        )
        .unwrap(),
    );
    let pricer = Arc::new(ModelProviderGoalUsagePricer::new(Arc::default()));
    let accounting_factory = Arc::new(
        RuntimeGoalOperationAccountingFactory::new(
            store.clone() as Arc<dyn GoalTaskRegistry>,
            tracker,
            "main",
            pricer,
        )
        .unwrap(),
    );
    let engine = Arc::new(runtime.execution_engine(accounting_factory));
    let coordinator = Arc::new(GoalExecutionRestartCoordinator::new());
    let supervisor = coordinator.new_supervisor(engine, source.clone()).await;
    let mut started = supervisor
        .submit(
            &source.snapshot().settings(),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "finish the task".into(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(started.response(), GoalResponse::Started(_)));
    assert!(
        supervisor
            .launch_after_response(&source, &mut started)
            .await
            .unwrap()
            .is_none()
    );
    timeout(Duration::from_secs(2), parent_started.notified())
        .await
        .expect("the admitted parent starts after its start acknowledgement");

    let session_id = ingress.session_key().durable_id();
    let target = supervisor
        .capture_external_cancellation(&session_id)
        .await
        .unwrap()
        .unwrap();
    let before_fence = store
        .current_goal_for_session(&session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(before_fence.status, TaskStatus::Running);
    assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 1);
    let fence = target.fence().await;
    let paused = store
        .current_goal_for_session(&session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(paused.status, TaskStatus::Paused);
    assert_eq!(paused.id, before_fence.id);
    assert_eq!(paused.execution_epoch, before_fence.execution_epoch + 1);
    let paused_goal = store.get_goal_task(&paused.id).await.unwrap().unwrap();
    assert_eq!(
        paused_goal.pause_reason,
        Some(GoalPauseReason::OperatorPaused)
    );
    let mut cancel = ::zeroclaw_spawn::spawn!(async move { fence.drain().await });
    assert!(
        timeout(Duration::from_millis(20), &mut cancel)
            .await
            .is_err(),
        "external cancellation must let the admitted operation settle before returning"
    );
    release_parent.notify_one();
    let cancellation = timeout(Duration::from_secs(2), cancel)
        .await
        .expect("external cancellation completes after the parent settles")
        .unwrap();
    if let Some(delivery) = cancellation.failure_notice {
        delivery.deliver().await.unwrap();
    }
    assert!(cancellation.operation_drained);
    assert!(cancellation.error.is_none());
    assert_eq!(cancellation.scopes.len(), 1);
    assert_eq!(cancellation.scopes[0].scope.task_id(), before_fence.id);
    assert_eq!(
        cancellation.scopes[0].scope.execution_epoch(),
        before_fence.execution_epoch
    );
    assert_eq!(
        cancellation.scopes[0].disposition,
        zeroclaw_goal::GoalExternalStopDisposition::Paused
    );
    assert_eq!(verifier_calls.load(Ordering::SeqCst), 0);
    assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 1);
    let current = store
        .current_goal_for_session(&ingress.session_key().durable_id())
        .await
        .unwrap()
        .unwrap();
    let goal = store.get_goal_task(&current.id).await.unwrap().unwrap();
    assert_eq!(current.status, TaskStatus::Paused);
    assert_eq!(goal.pause_reason, Some(GoalPauseReason::OperatorPaused));
    assert!(goal.pending_call_id.is_none());
}

#[tokio::test]
async fn external_cancel_cannot_pause_a_newer_goal_epoch() {
    exercise_external_cancel_preserves_newer_epoch(false).await;
}

#[tokio::test]
async fn external_cancel_preserves_a_newer_epoch_with_a_real_held_launch_owner() {
    exercise_external_cancel_preserves_newer_epoch(true).await;
}

async fn exercise_external_cancel_preserves_newer_epoch(owned_successor: bool) {
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let runtime = GoalRuntime::new(store.clone() as Arc<dyn GoalTaskRegistry>);
    let live = LiveConfig::new(valid_goal_config(true));
    let source = GoalHostSettingsSource::new(live.handle(), 42, "test-boot").unwrap();
    let ingress = matrix_ingress();
    let parent_started = Arc::new(Notify::new());
    let release_parent = Arc::new(Notify::new());
    let driver = Arc::new(PausingExecutionDriver {
        binding: GoalSessionBinding::new(ingress.session_key().clone()),
        execution_acquires: AtomicUsize::new(0),
        parent_started: Arc::clone(&parent_started),
        release_parent: Arc::clone(&release_parent),
        verifier_calls: Arc::new(AtomicUsize::new(0)),
    });
    let directory = TempDir::new().unwrap();
    let tracker = Arc::new(
        CostTracker::new(
            zeroclaw_config::schema::CostConfig {
                enabled: false,
                ..Default::default()
            },
            directory.path(),
        )
        .unwrap(),
    );
    let accounting_factory = Arc::new(
        RuntimeGoalOperationAccountingFactory::new(
            store.clone() as Arc<dyn GoalTaskRegistry>,
            tracker,
            "main",
            Arc::new(ModelProviderGoalUsagePricer::new(Arc::default())),
        )
        .unwrap(),
    );
    let supervisor = Arc::new(GoalExecutionSupervisor::new(Arc::new(
        runtime.execution_engine(accounting_factory),
    )));
    let mut started = supervisor
        .submit(
            &source.snapshot().settings(),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: zeroclaw_commands::goal::GoalBudgetSelection::Defaults,
                objective: "finish the task".into(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(started.response(), GoalResponse::Started(_)));
    assert!(
        supervisor
            .launch_after_response(&source, &mut started)
            .await
            .unwrap()
            .is_none()
    );
    timeout(Duration::from_secs(2), parent_started.notified())
        .await
        .expect("the admitted parent starts after its start acknowledgement");

    let session_id = ingress.session_key().durable_id();
    let current = store
        .current_goal_for_session(&session_id)
        .await
        .unwrap()
        .unwrap();
    let target = supervisor
        .capture_external_cancellation(&session_id)
        .await
        .unwrap()
        .unwrap();
    let after_capture = store
        .current_goal_for_session(&session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_capture.status, TaskStatus::Running);
    assert_eq!(after_capture.execution_epoch, current.execution_epoch);
    assert_eq!(
        store
            .pause_session_goal(
                &current.id,
                &session_id,
                current.execution_epoch,
                GoalPauseState {
                    reason: GoalPauseReason::OperatorPaused,
                    description: None,
                    blockers: Vec::new(),
                },
            )
            .await
            .unwrap(),
        GoalTransitionResult::Applied
    );
    let successor_scope =
        GoalExecutionScope::new(current.id.clone(), session_id.clone(), 3).unwrap();
    if owned_successor {
        let zeroclaw_goal::GoalControlAdmission::Queued { deferred, .. } = supervisor
            .admit_control(
                &source.snapshot().settings(),
                ingress.clone(),
                driver.clone(),
                GoalCommand::Resume { response: None },
            )
            .await
            .unwrap()
        else {
            panic!("Resume must wait for its exact predecessor");
        };
        let mut wait = Box::pin(deferred.wait());
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(wait.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert!(!supervisor.owns_scope(&successor_scope).await);
        release_parent.notify_one();
        let ready = timeout(Duration::from_secs(1), wait)
            .await
            .unwrap()
            .unwrap();
        let snapshot = source.snapshot();
        let commit = ready.commit(&snapshot.settings()).await.unwrap();
        let GoalResponse::Resumed(resumed) = commit.response() else {
            panic!("Resume must admit after its exact predecessor drains");
        };
        assert_eq!(resumed.task_id, current.id);
        assert_eq!(resumed.execution_epoch, successor_scope.execution_epoch());
        let mut submission = commit.release();
        assert!(supervisor.owns_scope(&successor_scope).await);

        // The old stop was captured before retirement but never fenced.
        // It cannot reactivate the retired worker or touch its successor.
        let cancellation = timeout(Duration::from_secs(1), async {
            target.fence().await.drain().await
        })
        .await
        .expect("retired stop must not wait on the held successor");
        assert!(cancellation.operation_drained);
        assert!(cancellation.scopes.is_empty());
        assert!(cancellation.error.is_none());
        assert!(cancellation.failure_notice.is_none());
        assert!(supervisor.owns_scope(&successor_scope).await);
        let live = store
            .current_goal_for_session(&session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(live.status, TaskStatus::Running);
        assert_eq!(live.execution_epoch, successor_scope.execution_epoch());
        assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 1);
        assert_eq!(driver.verifier_calls.load(Ordering::SeqCst), 0);
        supervisor
            .pause_before_launch(&mut submission, GoalPauseReason::OperatorPaused)
            .await
            .unwrap();
        assert!(!supervisor.owns_scope(&successor_scope).await);
        let paused = store
            .current_goal_for_session(&session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(paused.status, TaskStatus::Paused);
        assert_eq!(paused.execution_epoch, 4);
        return;
    }

    assert_eq!(
        store
            .resume_session_goal(&current.id, &session_id, 2, 1, "newer-epoch")
            .await
            .unwrap(),
        GoalTransitionResult::Applied
    );
    assert!(!supervisor.owns_scope(&successor_scope).await);

    let fence = target.fence().await;
    let mut cancel = ::zeroclaw_spawn::spawn!(async move { fence.drain().await });
    assert!(
        timeout(Duration::from_millis(20), &mut cancel)
            .await
            .is_err(),
        "external cancellation still drains its stale resident worker"
    );
    release_parent.notify_one();
    let cancellation = timeout(Duration::from_secs(2), cancel)
        .await
        .expect("stale external cancellation completes after the parent settles")
        .unwrap();
    if let Some(delivery) = cancellation.failure_notice {
        delivery.withdraw().await;
    }
    assert!(cancellation.operation_drained);
    assert_eq!(cancellation.scopes.len(), 1);
    assert_eq!(cancellation.scopes[0].scope.task_id(), current.id);
    assert_eq!(
        cancellation.scopes[0].scope.execution_epoch(),
        current.execution_epoch
    );
    assert_eq!(
        cancellation.scopes[0].disposition,
        zeroclaw_goal::GoalExternalStopDisposition::Unresolved
    );
    let error = cancellation
        .error
        .expect("an unowned Running successor must retain an invariant error");
    assert!(
        format!("{error:#}")
            .contains("Goal external-stop successor is Running without its exact owner")
    );
    assert_eq!(
        store
            .current_goal_for_session(&ingress.session_key().durable_id())
            .await
            .unwrap()
            .unwrap()
            .execution_epoch,
        3,
        "a stale worker may not fence the newer running epoch"
    );
    assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 1);
    assert_eq!(driver.verifier_calls.load(Ordering::SeqCst), 0);
}
