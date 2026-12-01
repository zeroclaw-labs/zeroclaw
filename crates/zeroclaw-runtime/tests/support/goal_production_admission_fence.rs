use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use tokio::sync::Mutex;
use zeroclaw_commands::goal::{GoalBudgetSelection, GoalCommand};
use zeroclaw_config::{
    goal::{GoalConfig, GoalVerifierConfig},
    providers::ModelProviderRef,
    schema::{Config, ModelProviderConfig, OpenAIModelProviderConfig},
};
use zeroclaw_goal::{
    GoalControlAdmission, GoalExecutionRestartCoordinator, GoalExecutionScope,
    GoalExecutionSubmission, GoalExecutionSupervisor, GoalHostSettings, GoalIngressContext,
    GoalIngressPrincipal, GoalParentTurnCheckpoint, GoalPauseReason, GoalResponse, GoalRuntime,
    GoalSessionBinding, GoalSessionDriver, GoalSessionExecutionLease, GoalSessionKey,
    GoalSessionLease, GoalTaskRegistry,
    accounting::{GoalOperationAccounting, GoalOperationAccountingFactory},
};

use super::keep_goal_admission_closed_before_policy_cutover;
use crate::control_plane::{SqliteTaskStore, TaskStatus};

struct AdmissionDriver {
    binding: GoalSessionBinding,
    command: Arc<Mutex<()>>,
    binds: AtomicUsize,
    execution_acquires: AtomicUsize,
}

#[async_trait]
impl GoalSessionDriver for AdmissionDriver {
    fn session_key(&self) -> &GoalSessionKey {
        self.binding.session_key()
    }

    async fn bind(&self, ingress: &GoalIngressContext) -> anyhow::Result<GoalSessionLease> {
        assert_eq!(ingress.session_key(), self.session_key());
        self.binds.fetch_add(1, Ordering::SeqCst);
        Ok(GoalSessionLease::new(
            self.binding.clone(),
            self.command.clone().lock_owned().await,
        ))
    }

    async fn acquire_execution(
        &self,
        _ingress: &GoalIngressContext,
        _scope: &GoalExecutionScope,
        _checkpoint: &GoalParentTurnCheckpoint,
    ) -> anyhow::Result<Box<dyn GoalSessionExecutionLease>> {
        self.execution_acquires.fetch_add(1, Ordering::SeqCst);
        anyhow::bail!("admission fixture must not acquire provider execution")
    }
}

struct NoProviderAccounting;

impl GoalOperationAccountingFactory for NoProviderAccounting {
    fn for_scope(&self, _scope: GoalExecutionScope) -> Arc<dyn GoalOperationAccounting> {
        panic!("admission fixture must not start provider accounting")
    }
}

fn goal_config() -> Config {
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
    config.providers.models.openai.insert(
        "default".to_owned(),
        OpenAIModelProviderConfig {
            base: ModelProviderConfig {
                model: Some("synthetic-goal-model".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    config.validate_goal_config().unwrap();
    config
}

fn session(session: &str) -> (GoalIngressContext, Arc<AdmissionDriver>) {
    let key = GoalSessionKey::matrix(session).unwrap();
    let ingress = GoalIngressContext::trusted(
        key.clone(),
        "main",
        "matrix:primary",
        GoalIngressPrincipal::Matrix {
            raw_mxid: "@admission-fixture:example.org".into(),
        },
    )
    .unwrap();
    let driver = Arc::new(AdmissionDriver {
        binding: GoalSessionBinding::new(key),
        command: Arc::default(),
        binds: AtomicUsize::new(0),
        execution_acquires: AtomicUsize::new(0),
    });
    (ingress, driver)
}

fn start() -> GoalCommand {
    GoalCommand::Start {
        budget: GoalBudgetSelection::Defaults,
        objective: "Complete the synthetic admission fixture".into(),
    }
}

async fn admit_direct(
    supervisor: &Arc<GoalExecutionSupervisor>,
    config: &Config,
    session: &(GoalIngressContext, Arc<AdmissionDriver>),
    command: GoalCommand,
) -> GoalExecutionSubmission {
    let settings = GoalHostSettings::from_config(config, 42, "fixture-boot").unwrap();
    let admission = supervisor
        .admit_control(&settings, session.0.clone(), session.1.clone(), command)
        .await
        .unwrap();
    let GoalControlAdmission::Direct(submission) = admission else {
        panic!("idle synthetic session must return a direct response: {admission:?}");
    };
    submission
}

async fn assert_fenced(
    supervisor: &Arc<GoalExecutionSupervisor>,
    config: &Config,
    session: &(GoalIngressContext, Arc<AdmissionDriver>),
    command: GoalCommand,
) {
    let (ingress, driver) = session;
    let binds = driver.binds.load(Ordering::SeqCst);
    let settings = GoalHostSettings::from_config(config, 42, "fixture-boot").unwrap();
    let error = supervisor
        .admit_control(&settings, ingress.clone(), driver.clone(), command)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Goal execution is quiescing for daemon restart"
    );
    assert_eq!(driver.binds.load(Ordering::SeqCst), binds);
    assert_eq!(driver.execution_acquires.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn production_goal_admission_stays_closed_before_policy_cutover() {
    let config = goal_config();
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let runtime = GoalRuntime::new(store.clone());
    let engine = Arc::new(runtime.execution_engine(Arc::new(NoProviderAccounting)));
    let open = GoalExecutionRestartCoordinator::new();
    let control = open.new_supervisor(engine.clone()).await;
    let fresh = session("matrix_room__fresh_example_org__admission-fixture_example_org");
    let paused = session("matrix_room__paused_example_org__admission-fixture_example_org");
    let fresh_id = fresh.0.session_key().durable_id();
    let paused_id = paused.0.session_key().durable_id();

    let mut seed = admit_direct(&control, &config, &paused, start()).await;
    let GoalResponse::Started(started) = seed.response() else {
        panic!("expected a Goal to seed the Resume fixture: {seed:?}");
    };
    let task_id = started.task_id.clone();
    control
        .pause_before_launch(&mut seed, GoalPauseReason::ExternalDependency)
        .await
        .unwrap();
    let before = store
        .current_goal_for_session(&paused_id)
        .await
        .unwrap()
        .unwrap();
    let before_goal = store.get_goal_task(&task_id).await.unwrap().unwrap();
    assert_eq!(before.id, task_id);
    assert_eq!(before.status, TaskStatus::Paused);

    let production = GoalExecutionRestartCoordinator::new();
    keep_goal_admission_closed_before_policy_cutover(&production).await;
    let fenced = production.new_supervisor(engine).await;
    let assert_admission_closed = async || {
        assert_fenced(&fenced, &config, &fresh, start()).await;
        assert_fenced(
            &fenced,
            &config,
            &paused,
            GoalCommand::Resume { response: None },
        )
        .await;
        assert!(
            store
                .current_goal_for_session(&fresh_id)
                .await
                .unwrap()
                .is_none()
        );
        let current = store
            .current_goal_for_session(&paused_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.id, task_id);
        assert_eq!(current.status, TaskStatus::Paused);
        assert_eq!(current.execution_epoch, before.execution_epoch);
        assert_eq!(
            store.get_goal_task(&task_id).await.unwrap().as_ref(),
            Some(&before_goal)
        );
    };
    assert_admission_closed().await;
    keep_goal_admission_closed_before_policy_cutover(&production).await;
    assert_admission_closed().await;
    production.quiesce_for_restart().await.unwrap();
    assert_admission_closed().await;

    let status = admit_direct(&fenced, &config, &paused, GoalCommand::Status).await;
    let GoalResponse::Status(status) = status.into_response() else {
        panic!("execution fence must not block Status");
    };
    assert_eq!(status.task_id, task_id);
    assert!(
        status.resumable,
        "the Resume fixture itself must be eligible"
    );
    assert_eq!(
        admit_direct(&fenced, &config, &paused, GoalCommand::Help)
            .await
            .into_response(),
        GoalResponse::Help
    );
    let cancelled = admit_direct(&fenced, &config, &paused, GoalCommand::Cancel)
        .await
        .into_response();
    assert!(
        matches!(cancelled, GoalResponse::Cancelled(projection) if projection.task_id == task_id)
    );
    let terminal = store
        .current_goal_for_session(&paused_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(terminal.id, task_id);
    assert_eq!(terminal.status, TaskStatus::Cancelled);

    // The same valid command, session and store still admit execution on a
    // coordinator outside the production fence.
    let mut started = admit_direct(&control, &config, &fresh, start()).await;
    let GoalResponse::Started(projection) = started.response() else {
        panic!("independent coordinator must admit Start: {started:?}");
    };
    let running = store
        .current_goal_for_session(&fresh_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(running.id, projection.task_id);
    assert_eq!(running.status, TaskStatus::Running);
    control
        .pause_before_launch(&mut started, GoalPauseReason::ExternalDependency)
        .await
        .unwrap();
}
