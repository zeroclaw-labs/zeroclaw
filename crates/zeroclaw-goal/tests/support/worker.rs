//! VT86 exercises the real executor checkpoint with scripted, non-provider work.

use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::{OwnedMutexGuard, Semaphore};
use zeroclaw_api::model_provider::ChatMessage;
use zeroclaw_goal::{
    GoalParentTurn, GoalVerifierResult, GoalVerifierTurn,
    accounting::{
        GoalOperationAccounting, GoalOperationAccountingFactory, GoalOperationGuard,
        GoalOperationRequest, GoalOperationSettlement,
    },
    task::GoalDispatchStart,
};

struct Script {
    lease_entered: Semaphore,
    entered: Semaphore,
    release: Semaphore,
    published: AtomicUsize,
    verified: AtomicUsize,
    hold_verifier: AtomicBool,
    verifier_entered: Semaphore,
    verifier_release: Semaphore,
}

impl Default for Script {
    fn default() -> Self {
        Self {
            lease_entered: Semaphore::new(0),
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
            published: AtomicUsize::new(0),
            verified: AtomicUsize::new(0),
            hold_verifier: AtomicBool::new(false),
            verifier_entered: Semaphore::new(0),
            verifier_release: Semaphore::new(0),
        }
    }
}

/// There are no physical provider attempts in this script. Accounting admission
/// or settlement would therefore be a fixture error, not a fabricated usage pass.
struct NoPhysicalAttempts;

#[async_trait]
impl GoalOperationAccounting for NoPhysicalAttempts {
    fn admission_guard(&self) -> Result<GoalOperationGuard> {
        bail!("script unexpectedly guarded a physical provider attempt")
    }

    async fn admit(&self, _request: GoalOperationRequest) -> Result<()> {
        bail!("script unexpectedly admitted a physical provider attempt")
    }

    async fn begin_dispatch(&self) -> Result<GoalDispatchStart> {
        bail!("script unexpectedly dispatched a physical provider attempt")
    }

    async fn settle(&self, _settlement: GoalOperationSettlement) -> Result<()> {
        bail!("script unexpectedly settled a physical provider attempt")
    }

    async fn release_unstarted(&self) -> Result<()> {
        bail!("script unexpectedly released a physical provider attempt")
    }

    async fn pricing_complete(&self) -> Result<bool> {
        Ok(true)
    }
}

impl GoalOperationAccountingFactory for NoPhysicalAttempts {
    fn for_scope(&self, _scope: GoalExecutionScope) -> Arc<dyn GoalOperationAccounting> {
        Arc::new(Self)
    }
}

struct WorkerDriver {
    ordinary: Arc<SerializedBoundaryDriver>,
    script: Arc<Script>,
}

#[async_trait]
impl GoalSessionDriver for WorkerDriver {
    fn session_key(&self) -> &GoalSessionKey {
        self.ordinary.session_key()
    }

    async fn bind(&self, ingress: &GoalIngressContext) -> Result<GoalSessionLease> {
        self.ordinary.bind(ingress).await
    }

    async fn try_turn_boundary(
        &self,
        ingress: &GoalIngressContext,
    ) -> Result<Option<GoalTurnBoundary>> {
        self.ordinary.try_turn_boundary(ingress).await
    }

    async fn await_turn_boundary(
        &self,
        ingress: &GoalIngressContext,
        checkpoint: &GoalParentTurnCheckpoint,
    ) -> Result<GoalTurnBoundary> {
        self.ordinary.await_turn_boundary(ingress, checkpoint).await
    }

    async fn acquire_execution(
        &self,
        _ingress: &GoalIngressContext,
        _scope: &GoalExecutionScope,
        checkpoint: &GoalParentTurnCheckpoint,
    ) -> Result<Box<dyn GoalSessionExecutionLease>> {
        self.script.lease_entered.add_permits(1);
        let guard = tokio::select! {
            biased;
            () = checkpoint.wait_closed() => bail!("script execution admission closed"),
            guard = self.ordinary.boundary.clone().lock_owned() => guard,
        };
        Ok(Box::new(WorkerLease {
            key: self.session_key().clone(),
            script: self.script.clone(),
            _guard: guard,
        }))
    }
}

struct WorkerLease {
    key: GoalSessionKey,
    script: Arc<Script>,
    _guard: OwnedMutexGuard<()>,
}

#[async_trait]
impl GoalSessionExecutionLease for WorkerLease {
    fn session_key(&self) -> &GoalSessionKey {
        &self.key
    }

    fn canonical_history(&self) -> Result<Vec<ChatMessage>> {
        Ok(vec![])
    }

    async fn run_parent_turn(
        &mut self,
        _scope: &GoalExecutionScope,
        _turn: GoalParentTurn,
    ) -> Result<String> {
        self.script.entered.add_permits(1);
        self.script.release.acquire().await?.forget();
        Ok("The bounded fixture is complete.".into())
    }

    async fn checkpoint_refused_parent_turn(&mut self, _scope: &GoalExecutionScope) -> Result<()> {
        anyhow::bail!("worker fixture does not exercise spend refusals")
    }

    async fn append_parent_candidate(&mut self, _candidate: String) -> Result<()> {
        self.script.published.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn run_verifier(
        &mut self,
        _scope: &GoalExecutionScope,
        _turn: GoalVerifierTurn,
    ) -> Result<GoalVerifierResult> {
        self.script.verified.fetch_add(1, Ordering::SeqCst);
        if self.script.hold_verifier.load(Ordering::SeqCst) {
            self.script.verifier_entered.add_permits(1);
            self.script.verifier_release.acquire().await?.forget();
        }
        Ok(GoalVerifierResult {
            response: r#"{"decision":"complete","reason":"The declared criterion is satisfied.","blockers":[]}"#.into(),
            attribution: None,
        })
    }
}

async fn launched_worker(
    hold_lease: bool,
) -> (
    Arc<WorkerDriver>,
    GoalIngressContext,
    Arc<Registry>,
    Arc<GoalExecutionSupervisor>,
    Option<OwnedMutexGuard<()>>,
) {
    let config = goal_config();
    let live = LiveConfig::new(config.clone());
    let settings_source = source(&live);
    let (ordinary, ingress) = serialized_fixture();
    let driver = Arc::new(WorkerDriver {
        ordinary,
        script: Arc::new(Script::default()),
    });
    let registry = Arc::new(Registry::default());
    let runtime = GoalRuntime::new(registry.clone());
    let supervisor = Arc::new(GoalExecutionSupervisor::new(Arc::new(
        runtime.execution_engine(Arc::new(NoPhysicalAttempts)),
    )));
    let mut submission = supervisor
        .submit(
            &settings(&config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                budget: GoalBudgetSelection::Defaults,
                objective: "Complete the bounded fixture".into(),
            },
        )
        .await
        .unwrap();
    let held = if hold_lease {
        Some(driver.ordinary.boundary.clone().lock_owned().await)
    } else {
        None
    };
    supervisor
        .launch_after_response(&settings_source, &mut submission)
        .await
        .unwrap();
    (driver, ingress, registry, supervisor, held)
}

async fn running_worker() -> (
    Arc<WorkerDriver>,
    GoalIngressContext,
    Arc<Registry>,
    Arc<GoalExecutionSupervisor>,
) {
    let (driver, ingress, registry, supervisor, _) = launched_worker(false).await;
    tokio::time::timeout(Duration::from_secs(1), driver.script.entered.acquire())
        .await
        .expect("actual parent operation must have started")
        .unwrap()
        .forget();
    (driver, ingress, registry, supervisor)
}

async fn launch_gap_control(
    command: GoalCommand,
    kind: GoalQueuedControl,
) -> (
    Arc<WorkerDriver>,
    GoalIngressContext,
    Arc<Registry>,
    Arc<GoalExecutionSupervisor>,
    GoalHostSettingsSource,
    GoalDeferredControl,
    OwnedMutexGuard<()>,
) {
    let config = goal_config();
    let live = LiveConfig::new(config.clone());
    let settings_source = source(&live);
    let (ordinary, ingress) = serialized_fixture();
    let driver = Arc::new(WorkerDriver {
        ordinary,
        script: Arc::new(Script::default()),
    });
    let registry = Arc::new(Registry::default());
    let supervisor = Arc::new(GoalExecutionSupervisor::new(Arc::new(
        GoalRuntime::new(registry.clone()).execution_engine(Arc::new(NoPhysicalAttempts)),
    )));
    let mut started = supervisor
        .submit(
            &settings(&config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                budget: GoalBudgetSelection::Defaults,
                objective: "bounded fixture".into(),
            },
        )
        .await
        .unwrap();
    let ordinary = driver.ordinary.boundary.clone().lock_owned().await;
    let admission = {
        let supervisor = supervisor.clone();
        let driver = driver.clone();
        let ingress = ingress.clone();
        let config = config.clone();
        zeroclaw_spawn::spawn!(async move {
            supervisor
                .admit_control(&settings(&config), ingress, driver, command)
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(1), async {
        while driver.ordinary.bind_starts.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let launch = {
        let supervisor = supervisor.clone();
        let settings_source = settings_source.clone();
        zeroclaw_spawn::spawn!(async move {
            supervisor
                .launch_after_response(&settings_source, &mut started)
                .await
        })
    };
    let deferred = queued(admission.await.unwrap().unwrap(), kind);
    launch.await.unwrap().unwrap();
    tokio::time::timeout(
        Duration::from_secs(1),
        driver.script.lease_entered.acquire(),
    )
    .await
    .unwrap()
    .unwrap()
    .forget();
    (
        driver,
        ingress,
        registry,
        supervisor,
        settings_source,
        deferred,
        ordinary,
    )
}

#[tokio::test]
async fn launch_gap_budget_precedes_first_operation() {
    let (driver, _, registry, supervisor, settings_source, deferred, ordinary) =
        launch_gap_control(
            GoalCommand::SetBudget(GoalBudgetSelection::Unlimited),
            GoalQueuedControl::Budget,
        )
        .await;
    drop(ordinary);
    let ready = tokio::time::timeout(Duration::from_secs(1), deferred.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(driver.script.entered.available_permits(), 0);
    let mut submission = ready
        .commit(&settings(&goal_config()))
        .await
        .unwrap()
        .release();
    supervisor
        .launch_after_response(&settings_source, &mut submission)
        .await
        .unwrap();
    driver.script.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(1), async {
        while registry.0.lock().unwrap().task.as_ref().unwrap().status != TaskStatus::Completed {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        registry.0.lock().unwrap().transitions,
        ["start", "budget", "finish"]
    );
    assert_eq!(driver.script.verified.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dropped_launch_gap_control_releases_worker() {
    let (driver, _, registry, _, _, deferred, ordinary) = launch_gap_control(
        GoalCommand::Pause { immediate: false },
        GoalQueuedControl::Pause,
    )
    .await;
    drop(deferred);
    drop(ordinary);
    driver.script.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(1), async {
        while registry.0.lock().unwrap().task.as_ref().unwrap().status != TaskStatus::Completed {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    wait_for_settlement(&registry).await;
    assert!(matches!(
        registry.0.lock().unwrap().intents[0].1,
        IntentState::Settled(GoalControlIntentSettlement::Abandoned { .. })
    ));
    assert_eq!(driver.script.verified.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn immediate_controls_close_migrated_launch_gap_ticket() {
    for command in [GoalCommand::Cancel, GoalCommand::Pause { immediate: true }] {
        let (driver, ingress, registry, supervisor, settings_source, deferred, _ordinary) =
            launch_gap_control(
                GoalCommand::Pause { immediate: false },
                GoalQueuedControl::Pause,
            )
            .await;
        let GoalControlAdmission::Direct(mut submission) = tokio::time::timeout(
            Duration::from_secs(1),
            supervisor.admit_control(&settings(&goal_config()), ingress, driver.clone(), command),
        )
        .await
        .unwrap()
        .unwrap() else {
            panic!("immediate control must not queue")
        };
        tokio::time::timeout(
            Duration::from_secs(1),
            supervisor.launch_after_response(&settings_source, &mut submission),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), deferred.wait())
                .await
                .unwrap()
                .is_err()
        );
        wait_for_settlement(&registry).await;
        assert!(matches!(
            registry.0.lock().unwrap().intents[0].1,
            IntentState::Settled(GoalControlIntentSettlement::Superseded { .. })
        ));
        assert_eq!(driver.script.entered.available_permits(), 0);
    }
}

#[tokio::test]
async fn restart_and_disposal_close_migrated_launch_gap_ticket() {
    for restart in [true, false] {
        let (driver, ingress, registry, supervisor, _, deferred, _ordinary) = launch_gap_control(
            GoalCommand::Pause { immediate: false },
            GoalQueuedControl::Pause,
        )
        .await;
        if restart {
            tokio::time::timeout(Duration::from_secs(1), supervisor.pause_for_restart())
                .await
                .unwrap()
                .unwrap();
        } else {
            tokio::time::timeout(
                Duration::from_secs(1),
                supervisor.dispose_session(&ingress.session_key().durable_id()),
            )
            .await
            .unwrap()
            .unwrap();
        }
        assert!(
            tokio::time::timeout(Duration::from_secs(1), deferred.wait())
                .await
                .unwrap()
                .is_err()
        );
        wait_for_settlement(&registry).await;
        assert!(!matches!(
            registry.0.lock().unwrap().intents[0].1,
            IntentState::Settled(GoalControlIntentSettlement::Applied)
        ));
        assert_eq!(driver.script.entered.available_permits(), 0);
    }
}

#[tokio::test]
async fn parked_launch_gap_waiter_moves_to_worker_checkpoint() {
    let config = goal_config();
    let live = LiveConfig::new(config.clone());
    let settings_source = source(&live);
    let (ordinary, ingress) = serialized_fixture();
    let driver = Arc::new(WorkerDriver {
        ordinary,
        script: Arc::new(Script::default()),
    });
    let registry = Arc::new(Registry::default());
    let supervisor = Arc::new(GoalExecutionSupervisor::new(Arc::new(
        GoalRuntime::new(registry.clone()).execution_engine(Arc::new(NoPhysicalAttempts)),
    )));
    let ordinary = driver.ordinary.boundary.clone().lock_owned().await;
    let start = queued(
        supervisor
            .admit_control(
                &settings(&config),
                ingress.clone(),
                driver.clone(),
                GoalCommand::Start {
                    budget: GoalBudgetSelection::Defaults,
                    objective: "bounded fixture".into(),
                },
            )
            .await
            .unwrap(),
        GoalQueuedControl::Start,
    );
    drop(ordinary);
    let mut submission = start
        .wait()
        .await
        .unwrap()
        .commit(&settings(&config))
        .await
        .unwrap()
        .release();
    let ordinary = driver.ordinary.boundary.clone().lock_owned().await;
    let pause = queued(
        supervisor
            .admit_control(
                &settings(&config),
                ingress,
                driver.clone(),
                GoalCommand::Pause { immediate: false },
            )
            .await
            .unwrap(),
        GoalQueuedControl::Pause,
    );
    let binds = driver.ordinary.bind_starts.load(Ordering::SeqCst);
    let wait = zeroclaw_spawn::spawn!(async move { pause.wait().await });
    tokio::time::timeout(Duration::from_secs(1), async {
        while driver.ordinary.bind_starts.load(Ordering::SeqCst) == binds {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    supervisor
        .launch_after_response(&settings_source, &mut submission)
        .await
        .unwrap();
    drop(ordinary);
    let ready = tokio::time::timeout(Duration::from_secs(1), wait)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(driver.script.entered.available_permits(), 0);
    let mut paused = ready.commit(&settings(&config)).await.unwrap().release();
    supervisor
        .launch_after_response(&settings_source, &mut paused)
        .await
        .unwrap();
    assert_eq!(registry.0.lock().unwrap().transitions, ["start", "pause"]);
    assert_eq!(driver.script.verified.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn launch_gap_controls_keep_fifo_before_first_operation() {
    let config = goal_config();
    let live = LiveConfig::new(config.clone());
    let settings_source = source(&live);
    let (ordinary, ingress) = serialized_fixture();
    let driver = Arc::new(WorkerDriver {
        ordinary,
        script: Arc::new(Script::default()),
    });
    let registry = Arc::new(Registry::default());
    let supervisor = Arc::new(GoalExecutionSupervisor::new(Arc::new(
        GoalRuntime::new(registry.clone()).execution_engine(Arc::new(NoPhysicalAttempts)),
    )));
    let ordinary = driver.ordinary.boundary.clone().lock_owned().await;
    let start = queued(
        supervisor
            .admit_control(
                &settings(&config),
                ingress.clone(),
                driver.clone(),
                GoalCommand::Start {
                    budget: GoalBudgetSelection::Defaults,
                    objective: "bounded fixture".into(),
                },
            )
            .await
            .unwrap(),
        GoalQueuedControl::Start,
    );
    drop(ordinary);
    let mut submission = start
        .wait()
        .await
        .unwrap()
        .commit(&settings(&config))
        .await
        .unwrap()
        .release();
    let ordinary = driver.ordinary.boundary.clone().lock_owned().await;
    let budget = queued(
        supervisor
            .admit_control(
                &settings(&config),
                ingress.clone(),
                driver.clone(),
                GoalCommand::SetBudget(GoalBudgetSelection::Unlimited),
            )
            .await
            .unwrap(),
        GoalQueuedControl::Budget,
    );
    let pause = queued(
        supervisor
            .admit_control(
                &settings(&config),
                ingress,
                driver.clone(),
                GoalCommand::Pause { immediate: false },
            )
            .await
            .unwrap(),
        GoalQueuedControl::Pause,
    );
    let second = zeroclaw_spawn::spawn!(async move { pause.wait().await });
    supervisor
        .launch_after_response(&settings_source, &mut submission)
        .await
        .unwrap();
    drop(ordinary);
    let first = tokio::time::timeout(Duration::from_secs(1), budget.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(!second.is_finished());
    assert_eq!(driver.script.entered.available_permits(), 0);
    let mut applied = first.commit(&settings(&config)).await.unwrap().release();
    supervisor
        .launch_after_response(&settings_source, &mut applied)
        .await
        .unwrap();
    let second = tokio::time::timeout(Duration::from_secs(1), second)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(driver.script.entered.available_permits(), 0);
    let mut paused = second.commit(&settings(&config)).await.unwrap().release();
    supervisor
        .launch_after_response(&settings_source, &mut paused)
        .await
        .unwrap();
    assert_eq!(
        registry.0.lock().unwrap().transitions,
        ["start", "budget", "pause"]
    );
    assert_eq!(driver.script.verified.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn queued_pause_in_launch_gap_reaches_next_parent_boundary() {
    let config = goal_config();
    let live = LiveConfig::new(config.clone());
    let settings_source = source(&live);
    let (ordinary, ingress) = serialized_fixture();
    let driver = Arc::new(WorkerDriver {
        ordinary,
        script: Arc::new(Script::default()),
    });
    let registry = Arc::new(Registry::default());
    let supervisor = Arc::new(GoalExecutionSupervisor::new(Arc::new(
        GoalRuntime::new(registry.clone()).execution_engine(Arc::new(NoPhysicalAttempts)),
    )));
    let mut started = supervisor
        .submit(
            &settings(&config),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                budget: GoalBudgetSelection::Defaults,
                objective: "bounded fixture".into(),
            },
        )
        .await
        .unwrap();
    let ordinary = driver.ordinary.boundary.clone().lock_owned().await;
    let pause = {
        let supervisor = supervisor.clone();
        let driver = driver.clone();
        let ingress = ingress.clone();
        let config = config.clone();
        zeroclaw_spawn::spawn!(async move {
            supervisor
                .admit_control(
                    &settings(&config),
                    ingress,
                    driver,
                    GoalCommand::Pause { immediate: false },
                )
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(1), async {
        while driver.ordinary.bind_starts.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let launch = {
        let supervisor = supervisor.clone();
        let settings_source = settings_source.clone();
        zeroclaw_spawn::spawn!(async move {
            supervisor
                .launch_after_response(&settings_source, &mut started)
                .await
        })
    };
    let deferred = queued(pause.await.unwrap().unwrap(), GoalQueuedControl::Pause);
    let wait = zeroclaw_spawn::spawn!(async move { deferred.wait().await });
    launch.await.unwrap().unwrap();
    tokio::time::timeout(
        Duration::from_secs(1),
        driver.script.lease_entered.acquire(),
    )
    .await
    .unwrap()
    .unwrap()
    .forget();
    assert!(!wait.is_finished());
    drop(ordinary);
    let ready = tokio::time::timeout(Duration::from_secs(1), wait)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(driver.script.entered.available_permits(), 0);
    assert_eq!(driver.script.published.load(Ordering::SeqCst), 0);
    assert_eq!(driver.script.verified.load(Ordering::SeqCst), 0);
    assert_eq!(registry.0.lock().unwrap().transitions, ["start"]);
    assert!(driver.ordinary.boundary.clone().try_lock_owned().is_err());
    let committed = tokio::time::timeout(Duration::from_secs(1), ready.commit(&settings(&config)))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        committed.response(),
        GoalResponse::TransitionPending(zeroclaw_goal::GoalPendingAction::Pause)
    ));
    let mut submission = committed.release();
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        supervisor.launch_after_response(&settings_source, &mut submission),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(result, Some(GoalResponse::Paused(_))));
    {
        let state = registry.0.lock().unwrap();
        assert_eq!(state.task.as_ref().unwrap().status, TaskStatus::Paused);
        assert_eq!(state.transitions, ["start", "pause"]);
        assert!(matches!(
            state.intents[0].1,
            IntentState::Settled(GoalControlIntentSettlement::Applied)
        ));
    }
    assert_eq!(driver.script.entered.available_permits(), 0);
    assert_eq!(driver.script.published.load(Ordering::SeqCst), 0);
    assert_eq!(driver.script.verified.load(Ordering::SeqCst), 0);
    assert!(retire_without_waiting(&supervisor).await);
}

#[tokio::test]
async fn restart_pause_write_failure_withdraws_the_lease_wait_without_failing_the_goal() {
    let (driver, _, registry, supervisor, held) = launched_worker(true).await;
    let _held = held.expect("ordinary work still owns the foreground lease");
    tokio::time::timeout(
        Duration::from_secs(1),
        driver.script.lease_entered.acquire(),
    )
    .await
    .expect("worker must be waiting to acquire execution")
    .unwrap()
    .forget();
    registry.0.lock().unwrap().restart_pause_write_failure = Some(Arc::new(Semaphore::new(0)));

    let error = tokio::time::timeout(Duration::from_secs(1), supervisor.pause_for_restart())
        .await
        .expect("restart must not wait for ordinary foreground work")
        .unwrap_err();

    assert_eq!(error.to_string(), "fixture restart pause write failed");
    assert_eq!(driver.script.entered.available_permits(), 0);
    assert_eq!(driver.script.published.load(Ordering::SeqCst), 0);
    assert_eq!(driver.script.verified.load(Ordering::SeqCst), 0);
    assert!(retire_without_waiting(&supervisor).await);
    let state = registry.0.lock().unwrap();
    assert_eq!(state.task.as_ref().unwrap().status, TaskStatus::Running);
    assert_eq!(state.transitions, ["start"]);
}

#[tokio::test]
async fn restart_pause_write_failure_fences_the_worker_and_preserves_the_error() {
    let (driver, _, registry, supervisor) = running_worker().await;
    let failed = Arc::new(Semaphore::new(0));
    registry.0.lock().unwrap().restart_pause_write_failure = Some(Arc::clone(&failed));

    let (restart, ()) = tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(supervisor.pause_for_restart(), async {
            failed.acquire().await.unwrap().forget();
            assert_eq!(driver.script.published.load(Ordering::SeqCst), 0);
            driver.script.release.add_permits(1);
        })
    })
    .await
    .expect("restart must drain the admitted operation without admitting another");

    assert_eq!(
        restart.unwrap_err().to_string(),
        "fixture restart pause write failed"
    );
    assert_eq!(driver.script.published.load(Ordering::SeqCst), 1);
    assert_eq!(driver.script.verified.load(Ordering::SeqCst), 0);
    assert!(retire_without_waiting(&supervisor).await);
    let state = registry.0.lock().unwrap();
    assert_eq!(state.task.as_ref().unwrap().status, TaskStatus::Running);
    assert_eq!(state.transitions, ["start"]);
}

#[tokio::test]
async fn custody_completed_worker_remains_owned_until_exact_drain() {
    let (driver, _, registry, supervisor) = running_worker().await;
    let scope = {
        let state = registry.0.lock().unwrap();
        let task = state.task.as_ref().unwrap();
        GoalExecutionScope::new(
            task.id.clone(),
            task.session_id.clone().unwrap(),
            task.execution_epoch,
        )
        .unwrap()
    };
    assert!(!retire_without_waiting(&supervisor).await);
    driver.script.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if registry.0.lock().unwrap().task.as_ref().unwrap().status == TaskStatus::Completed {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!retire_without_waiting(&supervisor).await);
    tokio::time::timeout(Duration::from_secs(1), supervisor.drain(&scope))
        .await
        .unwrap()
        .unwrap();
    assert!(retire_without_waiting(&supervisor).await);
}

#[tokio::test]
async fn worker_pause_and_budget_wait_for_published_parent_and_release_before_drain() {
    let config = goal_config();
    let live = LiveConfig::new(config.clone());
    let settings_source = source(&live);
    for (command, kind) in [
        (
            GoalCommand::Pause { immediate: false },
            GoalQueuedControl::Pause,
        ),
        (
            GoalCommand::SetBudget(GoalBudgetSelection::Unlimited),
            GoalQueuedControl::Budget,
        ),
    ] {
        let (driver, ingress, registry, supervisor) = running_worker().await;
        let deferred = queued(
            supervisor
                .admit_control(&settings(&config), ingress.clone(), driver.clone(), command)
                .await
                .unwrap(),
            kind,
        );
        assert_eq!(registry.0.lock().unwrap().transitions, ["start"]);
        let wait = zeroclaw_spawn::spawn!(async move { deferred.wait().await });
        tokio::task::yield_now().await;
        assert!(!wait.is_finished());
        driver.script.release.add_permits(1);
        let ready = tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(driver.script.published.load(Ordering::SeqCst), 1);
        assert_eq!(driver.script.verified.load(Ordering::SeqCst), 0);
        let committed =
            tokio::time::timeout(Duration::from_secs(1), ready.commit(&settings(&config)))
                .await
                .expect("commit must not drain the worker waiting on this ticket")
                .unwrap();
        assert!(driver.ordinary.boundary.clone().try_lock_owned().is_err());
        assert_eq!(driver.script.verified.load(Ordering::SeqCst), 0);
        let mut submission = committed.release();
        tokio::time::timeout(
            Duration::from_secs(1),
            supervisor.launch_after_response(&settings_source, &mut submission),
        )
        .await
        .expect("release must precede predecessor drain")
        .unwrap();
        if kind == GoalQueuedControl::Pause {
            assert_eq!(driver.script.verified.load(Ordering::SeqCst), 0);
            assert_eq!(
                registry.0.lock().unwrap().task.as_ref().unwrap().status,
                TaskStatus::Paused
            );
        } else {
            tokio::time::timeout(Duration::from_secs(1), async {
                while registry.0.lock().unwrap().task.as_ref().unwrap().status
                    != TaskStatus::Completed
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(driver.script.verified.load(Ordering::SeqCst), 1);
        }
    }
}

#[tokio::test]
async fn running_worker_rejects_start_and_resume_without_creating_intents() {
    let config = goal_config();
    let (driver, ingress, registry, supervisor) = running_worker().await;
    for command in [
        GoalCommand::Start {
            budget: GoalBudgetSelection::Defaults,
            objective: "Another goal".into(),
        },
        GoalCommand::Resume {
            response: Some("Choice A\nRetain the limits".into()),
        },
    ] {
        let GoalControlAdmission::Direct(submission) = supervisor
            .admit_control(&settings(&config), ingress.clone(), driver.clone(), command)
            .await
            .unwrap()
        else {
            panic!("invalid controls must not queue on the active worker")
        };
        assert!(matches!(submission.response(), GoalResponse::AlreadyActive));
        drop(submission);
    }
    assert!(registry.0.lock().unwrap().intents.is_empty());
    let scope = {
        let state = registry.0.lock().unwrap();
        let task = state.task.as_ref().unwrap();
        GoalExecutionScope::new(
            task.id.clone(),
            task.session_id.clone().unwrap(),
            task.execution_epoch,
        )
        .unwrap()
    };
    driver.script.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(1), supervisor.drain(&scope))
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn worker_controls_apply_fifo_without_admitting_a_verifier_between_them() {
    let config = goal_config();
    let live = LiveConfig::new(config.clone());
    let settings_source = source(&live);
    let (driver, ingress, registry, supervisor) = running_worker().await;
    let first = queued(
        supervisor
            .admit_control(
                &settings(&config),
                ingress.clone(),
                driver.clone(),
                GoalCommand::SetBudget(GoalBudgetSelection::Unlimited),
            )
            .await
            .unwrap(),
        GoalQueuedControl::Budget,
    );
    let second = queued(
        supervisor
            .admit_control(
                &settings(&config),
                ingress.clone(),
                driver.clone(),
                GoalCommand::Pause { immediate: false },
            )
            .await
            .unwrap(),
        GoalQueuedControl::Pause,
    );
    let second_wait = zeroclaw_spawn::spawn!(async move { second.wait().await });
    driver.script.release.add_permits(1);
    let first_ready = tokio::time::timeout(Duration::from_secs(1), first.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(
        !second_wait.is_finished(),
        "registration order, not waiter order, owns FIFO"
    );
    let mut first_submission = first_ready
        .commit(&settings(&config))
        .await
        .unwrap()
        .release();
    supervisor
        .launch_after_response(&settings_source, &mut first_submission)
        .await
        .unwrap();
    let second_ready = tokio::time::timeout(Duration::from_secs(1), second_wait)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(driver.script.verified.load(Ordering::SeqCst), 0);
    let mut second_submission = second_ready
        .commit(&settings(&config))
        .await
        .unwrap()
        .release();
    tokio::time::timeout(
        Duration::from_secs(1),
        supervisor.launch_after_response(&settings_source, &mut second_submission),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        registry.0.lock().unwrap().transitions,
        ["start", "budget", "pause"]
    );
    assert_eq!(driver.script.verified.load(Ordering::SeqCst), 0);
    assert!(
        registry
            .0
            .lock()
            .unwrap()
            .intents
            .iter()
            .all(|(_, state)| *state == IntentState::Settled(GoalControlIntentSettlement::Applied))
    );
}

#[tokio::test]
async fn immediate_cancel_closes_a_scheduled_control_before_draining_the_worker() {
    let config = goal_config();
    let live = LiveConfig::new(config.clone());
    let settings_source = source(&live);
    let (driver, ingress, registry, supervisor) = running_worker().await;
    let deferred = queued(
        supervisor
            .admit_control(
                &settings(&config),
                ingress.clone(),
                driver.clone(),
                GoalCommand::Pause { immediate: false },
            )
            .await
            .unwrap(),
        GoalQueuedControl::Pause,
    );
    driver.script.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(1), async {
        while driver.script.published.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // Keep the deferred owner alive. Cancel must close its issuing checkpoint;
    // waiting for that owner's release while holding the command lock deadlocks.
    let GoalControlAdmission::Direct(mut cancellation) = supervisor
        .admit_control(
            &settings(&config),
            ingress,
            driver.clone(),
            GoalCommand::Cancel,
        )
        .await
        .unwrap()
    else {
        panic!("cancel must never queue")
    };
    tokio::time::timeout(
        Duration::from_secs(1),
        supervisor.launch_after_response(&settings_source, &mut cancellation),
    )
    .await
    .expect("immediate fence must close the checkpoint before drain")
    .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), deferred.wait())
            .await
            .unwrap()
            .is_err()
    );
    wait_for_settlement(&registry).await;
    assert_eq!(
        registry.0.lock().unwrap().task.as_ref().unwrap().status,
        TaskStatus::Cancelled
    );
    assert_eq!(driver.script.verified.load(Ordering::SeqCst), 0);
    assert_eq!(registry.0.lock().unwrap().transitions, ["start", "finish"]);
    assert!(matches!(
        &registry.0.lock().unwrap().intents[0].1,
        IntentState::Settled(GoalControlIntentSettlement::Superseded { .. })
    ));
}

#[tokio::test]
async fn dropping_a_worker_control_abandons_the_intent_and_releases_execution() {
    let config = goal_config();
    let (driver, ingress, registry, supervisor) = running_worker().await;
    let deferred = queued(
        supervisor
            .admit_control(
                &settings(&config),
                ingress,
                driver.clone(),
                GoalCommand::Pause { immediate: false },
            )
            .await
            .unwrap(),
        GoalQueuedControl::Pause,
    );
    let scope = {
        let state = registry.0.lock().unwrap();
        let task = state.task.as_ref().unwrap();
        GoalExecutionScope::new(
            task.id.clone(),
            task.session_id.clone().unwrap(),
            task.execution_epoch,
        )
        .unwrap()
    };
    drop(deferred);
    wait_for_settlement(&registry).await;
    driver.script.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(1), supervisor.drain(&scope))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        registry.0.lock().unwrap().task.as_ref().unwrap().status,
        TaskStatus::Completed
    );
    assert_eq!(driver.script.verified.load(Ordering::SeqCst), 1);
    assert!(matches!(
        &registry.0.lock().unwrap().intents[0].1,
        IntentState::Settled(GoalControlIntentSettlement::Abandoned { .. })
    ));
}

#[tokio::test]
async fn completed_worker_falls_back_to_the_ordinary_boundary_without_duplicate_intents() {
    let config = goal_config();
    let (driver, ingress, registry, supervisor) = running_worker().await;
    driver.script.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(1), async {
        while registry.0.lock().unwrap().task.as_ref().unwrap().status != TaskStatus::Completed {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let ordinary = tokio::time::timeout(
        Duration::from_secs(1),
        driver.ordinary.boundary.clone().lock_owned(),
    )
    .await
    .unwrap();
    let predecessor = registry.0.lock().unwrap().task.as_ref().unwrap().id.clone();
    let deferred = queued(
        supervisor
            .admit_control(
                &settings(&config),
                ingress,
                driver.clone(),
                GoalCommand::Start {
                    budget: GoalBudgetSelection::Defaults,
                    objective: "Complete the next bounded fixture".into(),
                },
            )
            .await
            .unwrap(),
        GoalQueuedControl::Start,
    );
    {
        let state = registry.0.lock().unwrap();
        assert_eq!(state.intents.len(), 1);
        assert_eq!(
            state.intents[0].0.predecessor_task_id.as_deref(),
            Some(predecessor.as_str())
        );
        assert_eq!(state.task.as_ref().unwrap().status, TaskStatus::Completed);
    }
    drop(ordinary);
    let ready = tokio::time::timeout(Duration::from_secs(1), deferred.wait())
        .await
        .unwrap()
        .unwrap();
    let mut submission = ready.commit(&settings(&config)).await.unwrap().release();
    assert!(matches!(submission.response(), GoalResponse::Started(_)));
    // This case proves admission fallback, not a second provider execution.
    supervisor
        .pause_before_launch(
            &mut submission,
            zeroclaw_goal::GoalPauseReason::OperatorPaused,
        )
        .await
        .unwrap();
    assert_eq!(registry.0.lock().unwrap().intents.len(), 1);
    assert_eq!(driver.script.published.load(Ordering::SeqCst), 1);
    assert_eq!(driver.script.verified.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn pause_registered_during_verification_precedes_the_verifiers_completion_transition() {
    let config = goal_config();
    let live = LiveConfig::new(config.clone());
    let settings_source = source(&live);
    let (driver, ingress, registry, supervisor) = running_worker().await;
    driver.script.hold_verifier.store(true, Ordering::SeqCst);
    driver.script.release.add_permits(1);
    tokio::time::timeout(
        Duration::from_secs(1),
        driver.script.verifier_entered.acquire(),
    )
    .await
    .unwrap()
    .unwrap()
    .forget();
    let deferred = queued(
        supervisor
            .admit_control(
                &settings(&config),
                ingress,
                driver.clone(),
                GoalCommand::Pause { immediate: false },
            )
            .await
            .unwrap(),
        GoalQueuedControl::Pause,
    );
    assert_eq!(
        registry.0.lock().unwrap().task.as_ref().unwrap().status,
        TaskStatus::Running
    );
    assert_eq!(registry.0.lock().unwrap().transitions, ["start"]);
    let wait = zeroclaw_spawn::spawn!(async move { deferred.wait().await });
    tokio::task::yield_now().await;
    assert!(!wait.is_finished());
    driver.script.verifier_release.add_permits(1);
    let ready = tokio::time::timeout(Duration::from_secs(1), wait)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        registry.0.lock().unwrap().task.as_ref().unwrap().status,
        TaskStatus::Running
    );
    let committed = tokio::time::timeout(Duration::from_secs(1), ready.commit(&settings(&config)))
        .await
        .unwrap()
        .unwrap();
    let mut submission = committed.release();
    tokio::time::timeout(
        Duration::from_secs(1),
        supervisor.launch_after_response(&settings_source, &mut submission),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(registry.0.lock().unwrap().transitions, ["start", "pause"]);
    assert_eq!(
        registry.0.lock().unwrap().task.as_ref().unwrap().status,
        TaskStatus::Paused
    );
    assert_eq!(driver.script.published.load(Ordering::SeqCst), 1);
    assert_eq!(driver.script.verified.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dropping_ready_without_commit_releases_the_ticket_and_abandons_the_intent() {
    let config = goal_config();
    let (driver, ingress, registry, supervisor) = running_worker().await;
    let deferred = queued(
        supervisor
            .admit_control(
                &settings(&config),
                ingress,
                driver.clone(),
                GoalCommand::Pause { immediate: false },
            )
            .await
            .unwrap(),
        GoalQueuedControl::Pause,
    );
    let scope = {
        let state = registry.0.lock().unwrap();
        let task = state.task.as_ref().unwrap();
        GoalExecutionScope::new(
            task.id.clone(),
            task.session_id.clone().unwrap(),
            task.execution_epoch,
        )
        .unwrap()
    };
    driver.script.release.add_permits(1);
    let ready = tokio::time::timeout(Duration::from_secs(1), deferred.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(driver.script.verified.load(Ordering::SeqCst), 0);
    drop(ready);
    wait_for_settlement(&registry).await;
    tokio::time::timeout(Duration::from_secs(1), supervisor.drain(&scope))
        .await
        .unwrap()
        .unwrap();
    assert!(driver.ordinary.command.try_lock().is_ok());
    assert_eq!(
        registry.0.lock().unwrap().task.as_ref().unwrap().status,
        TaskStatus::Completed
    );
    assert!(matches!(
        &registry.0.lock().unwrap().intents[0].1,
        IntentState::Settled(GoalControlIntentSettlement::Abandoned { .. })
    ));
}
