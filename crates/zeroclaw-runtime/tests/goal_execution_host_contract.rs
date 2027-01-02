use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use async_trait::async_trait;
use std::{collections::VecDeque, path::PathBuf, sync::Mutex as StdMutex};
use zeroclaw_api::model_provider::ChatMessage;
use zeroclaw_commands::goal::GoalCommand;
use zeroclaw_config::{
    api_error::{ConfigApiCode, ConfigApiError},
    goal::{GoalBudgetLimits as ConfigGoalBudgetLimits, GoalConfig},
    providers::ModelProviderRef,
    schema::{Config, OpenAIModelProviderConfig},
};
use zeroclaw_goal::accounting::{
    GoalAccountingFailure, GoalOperationAccounting, GoalOperationAccountingFactory,
    GoalOperationRequest, GoalOperationSettlement,
};
use zeroclaw_goal::{
    GoalController, GoalExecutionHost, GoalExecutionScope, GoalHostSettings, GoalIngressContext,
    GoalIngressPrincipal, GoalParentTurn, GoalResponse, GoalRuntime, GoalSessionBinding,
    GoalSessionDriver, GoalSessionExecutionLease, GoalSessionKey, GoalSessionLease,
    GoalVerifierResult, GoalVerifierTurn,
};
use zeroclaw_infra::{session_backend::SessionBackend, session_sqlite::SqliteSessionBackend};
use zeroclaw_runtime::control_plane::{
    GoalAccountingState, GoalPauseReason, GoalPauseState, GoalTaskRecord, GoalTaskRegistry,
    GoalTransitionResult, SqliteTaskStore, TaskContinuationContext, TaskRecord, TaskStatus,
};

struct RecordingDriver {
    binding: GoalSessionBinding,
    binds: AtomicUsize,
    execution_acquires: AtomicUsize,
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

    fn canonical_history(&self) -> anyhow::Result<Vec<zeroclaw_api::model_provider::ChatMessage>> {
        Ok(Vec::new())
    }

    async fn run_parent_turn(
        &mut self,
        _scope: &GoalExecutionScope,
        turn: GoalParentTurn,
    ) -> anyhow::Result<String> {
        Ok(format!("parent:{}", turn.objective))
    }

    async fn checkpoint_refused_parent_turn(
        &mut self,
        _scope: &GoalExecutionScope,
    ) -> anyhow::Result<()> {
        anyhow::bail!("recording fixture does not execute tool turns")
    }

    async fn run_verifier(
        &mut self,
        _scope: &GoalExecutionScope,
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
}

struct ExecutionDriver {
    binding: GoalSessionBinding,
    execution_acquires: AtomicUsize,
    delivered: Arc<AtomicUsize>,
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

    fn canonical_history(&self) -> anyhow::Result<Vec<zeroclaw_api::model_provider::ChatMessage>> {
        Ok(Vec::new())
    }

    async fn run_parent_turn(
        &mut self,
        _operation: &GoalExecutionScope,
        _turn: GoalParentTurn,
    ) -> anyhow::Result<String> {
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
        _operation: &GoalExecutionScope,
        _turn: GoalVerifierTurn,
    ) -> anyhow::Result<GoalVerifierResult> {
        anyhow::bail!("lease execution test does not run verifier turns")
    }

    async fn append_parent_candidate(&mut self, _candidate: String) -> anyhow::Result<()> {
        anyhow::bail!("lease execution test does not deliver candidates")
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
        "matrix:primary",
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
        "zerocode:local",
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
            verifier: zeroclaw_config::goal::GoalVerifierConfig {
                model_provider: ModelProviderRef::new(verifier),
                model: None,
            },
        },
        ..Default::default()
    };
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
        match host.acquire_execution(&invalid, start, &scope).await {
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
        host.acquire_execution(&host_settings(&restored), fresh_submission, &scope)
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
        let config = goal_config(
            false,
            verifier,
            ConfigGoalBudgetLimits {
                token_limit: Some(100),
                cost_limit_usd: Some(1.0),
            },
        );
        assert!(config.validate().is_ok());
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

    let error = match host
        .acquire_execution(&host_settings(&config), submission, &scope)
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

    let mut lease = host
        .acquire_execution(&host_settings(&config), submission, &scope)
        .await
        .unwrap();

    assert!(lease.canonical_history().unwrap().is_empty());
    assert_eq!(
        lease
            .run_parent_turn(
                &scope,
                GoalParentTurn {
                    objective: "finish the task".into(),
                    working_history: Vec::new(),
                }
            )
            .await
            .unwrap(),
        "parent:finish the task"
    );
    assert_eq!(
        lease
            .run_verifier(
                &scope,
                GoalVerifierTurn {
                    objective: "finish the task".into(),
                    candidate: "candidate".into(),
                }
            )
            .await
            .unwrap()
            .response,
        "verifier:candidate"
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
    ParentSpendRefusal,
    VerifierSpendRefusal,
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
    ParentUncleanSpendRefusalWithUnknownUsage,
    PauseDuringRefusalCheckpoint,
    ParentSpendRefusalWithUnknownUsage,
    PauseThenSpendRefusal,
    PauseDuringAppend,
    PauseDuringVerifier,
    ParentError,
    PauseThenParentError,
    PauseThenEmptyParent,
    ParentAccountingFailure,
    VerifierAccountingFailure,
    SettleIncomplete,
    ParentOutcomeUnknown,
    ParentFallbackOutcomeUnknown,
    ParentAnthropic(AnthropicCase),
    PauseAfterParentOutcomeUnknown,
    PauseBeforeParentOutcomeUnknown,
    VerifierOutcomeUnknown,
    CorruptLedgerAfterParent,
    CorruptGoalAfterParent,
    CorruptGoalAfterVerifier,
    CorruptTaskAfterAppend,
    CorruptTaskAfterContinue,
    AbandonWithBlockedLedger,
    DropSettlement,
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
    MissingTerminalTopOutput { emit_events: bool },
    UnattributedTerminal,
    CostLimitedUnpricedHandoff,
    KnownUnbilledFallback,
    KnownUnbilledFallbackStreamed,
    UnknownChargeFallback,
    MissingOutputFallback,
    UnattributedTerminalRefusal,
    AllRefused(&'static str),
}

impl AnthropicCase {
    fn emits_events(self) -> bool {
        matches!(
            self,
            Self::CompleteHandoffStreamed
                | Self::KnownUnbilledFallbackStreamed
                | Self::MissingTerminalTopOutput { emit_events: true }
        )
    }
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
    partial_history: Vec<ChatMessage>,
    partial_input_len: usize,
}

impl ScriptedLease {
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
            })
            .await
    }

    async fn run_real_budget_tool_loop(
        &mut self,
        mut history: Vec<ChatMessage>,
    ) -> anyhow::Result<String> {
        use zeroclaw_runtime::agent::turn::{
            LoopKnobs, ResolvedAgentExecution, ResolvedModelAccess, ToolLoop, run_tool_call_loop,
        };
        use zeroclaw_runtime::tools::scoped::{ScopedAssembly, ScopedToolRegistry};

        if history.is_empty() {
            history.push(ChatMessage::user("perform the fixture work"));
        }
        self.partial_input_len = history.len();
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
        let result =
            zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED
                .scope(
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
                            context_limits:
                                zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(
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
                        new_messages_out: None,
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
                )
                .await;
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
            let positions: Vec<usize> = history
                .iter()
                .enumerate()
                .filter_map(|(index, row)| (row.role == "tool").then_some(index))
                .collect();
            match fault {
                ReplayFault::Missing if !positions.is_empty() => {
                    history.remove(*positions.last().unwrap());
                }
                ReplayFault::Duplicate if !positions.is_empty() => {
                    let index = positions[0];
                    history.insert(index + 1, history[index].clone());
                }
                ReplayFault::Stray if !positions.is_empty() => {
                    history[positions[0]] =
                        ChatMessage::tool(r#"{"tool_call_id":"stray","content":"fixture result"}"#);
                }
                ReplayFault::Reordered if positions.len() >= 2 => {
                    history.swap(positions[0], positions[1])
                }
                _ => {}
            }
        }
        self.partial_history = history;
        result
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
        let streamed = case.emits_events();
        let cached_handoff = matches!(case, AnthropicCase::CompleteHandoffStreamed);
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
            } else if cached_handoff {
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
                | AnthropicCase::MissingTerminalTopOutput { .. }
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
                    | AnthropicCase::MissingTerminalTopOutput { .. }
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
            } else if cached_handoff {
                serde_json::json!({"type": "message", "model": "model-a", "input_tokens": 10,
                    "cache_read_input_tokens": 4, "cache_creation_input_tokens": 1, "output_tokens": 2})
            } else {
                serde_json::json!({"type": "message", "model": "model-a", "input_tokens": 100, "output_tokens": 10})
            };
            usage["iterations"] = serde_json::json!([first, terminal]);
        }
        if matches!(case, AnthropicCase::MissingTerminalTopOutput { .. }) {
            usage.as_object_mut().unwrap().remove("output_tokens");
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
        assert_eq!(
            self.store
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

    fn corrupt_task_record(&self, scope: &GoalExecutionScope) -> anyhow::Result<()> {
        let conn = rusqlite::Connection::open(&self.control_db)?;
        assert_eq!(
            conn.execute(
                "UPDATE tasks SET depth = 'corrupt' WHERE id = ?1",
                rusqlite::params![scope.task_id()],
            )?,
            1
        );
        Ok(())
    }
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
    ) -> anyhow::Result<Box<dyn GoalSessionExecutionLease>> {
        Ok(Box::new(ScriptedLease {
            session_key: self.binding.session_key().clone(),
            store: Arc::clone(&self.store),
            sessions: Arc::clone(&self.sessions),
            script: Arc::clone(&self.script),
            scope: None,
            control_db: self.control_db.clone(),
            ledger_file: self.ledger_file.clone(),
            partial_history: Vec::new(),
            partial_input_len: 0,
        }))
    }
}

#[async_trait]
impl GoalSessionExecutionLease for ScriptedLease {
    fn session_key(&self) -> &GoalSessionKey {
        &self.session_key
    }

    fn canonical_history(&self) -> anyhow::Result<Vec<ChatMessage>> {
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
        scope: &GoalExecutionScope,
        turn: GoalParentTurn,
    ) -> anyhow::Result<String> {
        let real_history = turn.working_history.clone();
        if self.scope.is_none() {
            self.scope = Some(scope.clone());
        }
        let fault = {
            let mut script = self.script.lock().unwrap();
            script.steps.push(ScriptedStep::Parent(
                turn.working_history
                    .into_iter()
                    .map(|message| (message.role, message.content))
                    .collect(),
            ));
            script.fault
        };
        match fault {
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
            Some(ScriptedFault::ParentSpendRefusal) => {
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
                return Ok(candidate);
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
        Ok(self.script.lock().unwrap().parents.pop_front().unwrap())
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
            let raw = &self.partial_history[self.partial_input_len..];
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
        scope: &GoalExecutionScope,
        turn: GoalVerifierTurn,
    ) -> anyhow::Result<GoalVerifierResult> {
        let fault = {
            let mut script = self.script.lock().unwrap();
            script.steps.push(ScriptedStep::Verifier(turn.candidate));
            script.fault
        };
        match fault {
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
            Some(ScriptedFault::VerifierSpendRefusal) => {
                return Err(Self::ordinary_spend_refusal(true));
            }
            Some(ScriptedFault::PauseDuringVerifier) => self.pause(scope).await,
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
            Some(ScriptedFault::CorruptTaskAfterContinue) => self.corrupt_task_record(scope)?,
            _ => {}
        }
        Ok(GoalVerifierResult {
            response: self.script.lock().unwrap().verifiers.pop_front().unwrap(),
            attribution: None,
        })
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
            self.corrupt_task_record(scope)?;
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
        self.runtime
            .execution_engine(Arc::new(ScriptedAccountingFactory))
            .run(&host_settings(&self.config), self.request.take().unwrap())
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
        rusqlite::Connection::open(&self.driver.control_db)
            .unwrap()
            .query_row(
                "SELECT status, error FROM tasks WHERE id = ?1",
                rusqlite::params![self.scope.task_id()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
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
    let result = fixture
        .runtime
        .execution_engine(factory)
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await;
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
                    fixture.runtime.execution_engine(factory).run(
                        &host_settings(&fixture.config),
                        fixture.request.take().unwrap(),
                    ),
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
    let outcome = fixture
        .runtime
        .execution_engine(factory)
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await
        .unwrap();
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
    let error = fixture
        .runtime
        .execution_engine(factory)
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("cost storage"));
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_missing_or_invalid")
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
    let outcome = fixture
        .runtime
        .execution_engine(factory)
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await
        .unwrap();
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
    let error = fixture.run().await.unwrap_err();
    let rendered = format!("{error:#}");
    assert!(rendered.contains("Goal verifier pause lost its execution fence"));
    assert!(rendered.contains("Goal failure lost its execution fence"));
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
    let error = fixture
        .runtime
        .execution_engine(Arc::new(PauseDuringPricingFactory(Arc::clone(
            &fixture.store,
        ))))
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await
        .unwrap_err();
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
    assert!(fixture.run().await.is_err());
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
    assert!(fixture.run().await.is_err());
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
    let error = fixture
        .runtime
        .execution_engine(factory)
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await
        .unwrap_err();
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
    let error = fixture
        .runtime
        .execution_engine(Arc::new(FailingPricingFactory {
            fail_on_call,
            pause_before_failure: None,
        }))
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("fixture pricing ledger read failed"));
    assert!(
        error
            .to_string()
            .contains("fixture pricing ledger read failed")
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
    let error = fixture
        .runtime
        .execution_engine(Arc::new(FailingPricingFactory {
            fail_on_call: 1,
            pause_before_failure: Some(Arc::clone(&fixture.store)),
        }))
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await
        .unwrap_err();
    let rendered = format!("{error:#}");
    assert!(rendered.contains("fixture pricing ledger read failed"));
    assert!(rendered.contains("Goal failure lost its execution fence"));
    assert!(
        error
            .to_string()
            .contains("fixture pricing ledger read failed")
    );
    assert!(
        error
            .to_string()
            .contains("Goal failure lost its execution fence")
    );
    assert_eq!(
        error
            .to_string()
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
async fn engine_parent_unknown_outcome_preserves_error_and_accounting_reason() {
    let mut fixture = EngineFixture::new(&[], &[], Some(ScriptedFault::ParentOutcomeUnknown)).await;
    let error = fixture.run().await.unwrap_err();
    let rendered = format!("{error:#}");
    assert!(rendered.contains("fixture parent interrupted"));
    assert!(rendered.contains("outcome of an earlier Goal model call is unknown"));
    assert!(error.to_string().contains("fixture parent interrupted"));
    assert!(
        error
            .to_string()
            .contains("outcome of an earlier Goal model call is unknown")
    );
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_missing_or_invalid")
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
    let result = fixture
        .runtime
        .execution_engine(factory)
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await;
    assert!(result.is_err());
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_missing_or_invalid")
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
    assert!(error.to_string().contains("fixture verifier interrupted"));
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_missing_or_invalid")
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
    assert!(error.to_string().contains("fixture parent interrupted"));
    assert!(
        error
            .to_string()
            .contains("outcome of an earlier Goal model call is unknown")
    );
    assert_eq!(
        error
            .to_string()
            .matches("fixture parent interrupted")
            .count(),
        1
    );
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_missing_or_invalid")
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
        Some("accounting_missing_or_invalid")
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
        Some("accounting_missing_or_invalid")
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
    let _result = fixture
        .runtime
        .execution_engine(factory)
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await;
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
        let error = fixture
            .runtime
            .execution_engine(factory)
            .run(
                &host_settings(&fixture.config),
                fixture.request.take().unwrap(),
            )
            .await
            .unwrap_err();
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
    let result = fixture
        .runtime
        .execution_engine(factory.clone())
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await;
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
        fixture
            .runtime
            .execution_engine(factory.clone())
            .run(&host_settings(&fixture.config), request)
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
            .runtime
            .execution_engine(Arc::new(SummaryFaultFactory {
                inner,
                probe: Arc::clone(&probe),
            }))
            .run(
                &host_settings(&fixture.config),
                fixture.request.take().unwrap(),
            )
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
                Some("accounting_missing_or_invalid")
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
            assert_eq!(error.to_string().matches(&detail).count(), 1, "{error}");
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
                .runtime
                .execution_engine(Arc::new(SummaryFaultFactory {
                    inner,
                    probe: Arc::clone(&probe),
                }))
                .run(
                    &host_settings(&fixture.config),
                    fixture.request.take().unwrap(),
                )
                .await;

            assert_eq!(fixture.task().await.status, TaskStatus::Failed, "{fault:?}");
            assert_eq!(
                fixture.reason().await.as_deref(),
                Some("accounting_missing_or_invalid"),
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
            assert_eq!(error.to_string().matches(&detail).count(), 1, "{error}");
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
            fixture.runtime.execution_engine(factory.clone()).run(
                &host_settings(&fixture.config),
                fixture.request.take().unwrap(),
            ),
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
        TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(
                Some(context.clone()),
                fixture
                    .runtime
                    .execution_engine(factory.clone())
                    .run(&host_settings(&fixture.config), request),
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
    let outcome = fixture
        .runtime
        .execution_engine(factory)
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await
        .unwrap();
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
    fixture
        .runtime
        .execution_engine(factory.clone())
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await
        .unwrap();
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
        fixture
            .runtime
            .execution_engine(factory.clone())
            .run(&host_settings(&fixture.config), request)
            .await
            .unwrap();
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
    let error = fixture
        .runtime
        .execution_engine(factory)
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await
        .unwrap_err();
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
    let error = fixture
        .runtime
        .execution_engine(factory)
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await
        .unwrap_err();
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
    let outcome = fixture
        .runtime
        .execution_engine(factory)
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await
        .unwrap();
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
    let outcome = fixture
        .runtime
        .execution_engine(factory)
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await
        .unwrap();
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
    let outcome = fixture
        .runtime
        .execution_engine(factory)
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await
        .unwrap();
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
    let error = fixture
        .runtime
        .execution_engine(factory)
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("accounting"));
    assert_eq!(fixture.task().await.status, TaskStatus::Failed);
    assert_eq!(
        fixture.reason().await.as_deref(),
        Some("accounting_missing_or_invalid")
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
    let error = fixture
        .runtime
        .execution_engine(factory)
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await
        .unwrap_err();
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
    let outcome = fixture
        .runtime
        .execution_engine(factory)
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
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
    let mut fixture = EngineFixture::new(&[], &[], Some(ScriptedFault::ParentSpendRefusal)).await;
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
    let mut fixture =
        EngineFixture::new(&["answer"], &[], Some(ScriptedFault::VerifierSpendRefusal)).await;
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
        Some(ScriptedFault::ParentSpendRefusal),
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
        Some("accounting_missing_or_invalid")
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
        Some("accounting_missing_or_invalid")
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
    let mut fixture = EngineFixture::new(&[], &[], Some(ScriptedFault::ParentSpendRefusal)).await;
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
        // Keep this host fixture in its existing isolated test process.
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
        AnthropicCase::MissingTerminalTopOutput { emit_events: false },
        AnthropicCase::MissingTerminalTopOutput { emit_events: true },
        AnthropicCase::UnattributedTerminal,
        AnthropicCase::CostLimitedUnpricedHandoff,
    ];
    for (case, ingress) in cases.into_iter().flat_map(|case| {
        [matrix_ingress(), zerocode_ingress("main")].map(|ingress| (case, ingress))
    }) {
        let overflow = matches!(case, AnthropicCase::OverflowingNativeInput);
        let cost_limited_unpriced = matches!(case, AnthropicCase::CostLimitedUnpricedHandoff);
        let missing_top_output = matches!(case, AnthropicCase::MissingTerminalTopOutput { .. });
        let mut fixture = EngineFixture::with_ingress(
            &[],
            &[SCRIPTED_COMPLETE],
            Some(ScriptedFault::ParentAnthropic(case)),
            ingress.clone(),
        )
        .await;
        assert_eq!(
            fixture
                .store
                .update_session_goal_limits(
                    fixture.scope.task_id(),
                    fixture.scope.session_id(),
                    fixture.scope.execution_epoch(),
                    (!overflow && !missing_top_output).then_some(1_000),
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
        let streamed = case.emits_events();
        let cached_handoff = matches!(case, AnthropicCase::CompleteHandoffStreamed);
        let engine = fixture.runtime.execution_engine(factory);
        let settings = host_settings(&fixture.config);
        let request = fixture.request.take().unwrap();
        let result = if streamed {
            use zeroclaw_runtime::agent::cost::{
                TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext,
            };
            let context = ToolLoopCostTrackingContext::new(Arc::clone(&tracker), pricing);
            TOOL_LOOP_COST_TRACKING_CONTEXT
                .scope(Some(context), engine.run(&settings, request))
                .await
        } else {
            engine.run(&settings, request).await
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
                | AnthropicCase::MissingTerminalTopOutput { .. }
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
                    "accounting_missing_or_invalid"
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
            } else if cached_handoff {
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
            assert_eq!(
                rows[0].usage.total_tokens,
                if cached_handoff { 17 } else { 110 }
            );
        }
        let terminal = rows.last().unwrap();
        if overflow {
            assert_eq!(terminal.usage.input_tokens, u64::MAX);
            assert_eq!(terminal.usage.output_tokens, 0);
            assert_eq!(terminal.usage.cached_input_tokens, 1);
        } else {
            assert_eq!(
                terminal.usage.total_tokens,
                if cached_handoff { 17 } else { 55 }
            );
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
        if (complete_handoff && !cached_handoff) || missing_top_output {
            assert!((rows[0].usage.cost_usd - 0.00012).abs() < 1e-12);
            assert!((terminal.usage.cost_usd - 0.00017).abs() < 1e-12);
        }
        if cached_handoff {
            assert_eq!(rows[0].usage.input_tokens, 15);
            assert_eq!(rows[0].usage.cached_input_tokens, 4);
            assert_eq!(rows[0].usage.cache_creation_input_tokens, 1);
            assert!((rows[0].usage.cost_usd - 0.000_017_5).abs() < 1e-12);
            assert!((terminal.usage.cost_usd - 0.000_056).abs() < 1e-12);
        }
        if streamed || missing_top_output {
            assert!(rows.iter().all(|row| {
                row.task_id.as_deref() == Some(fixture.scope.task_id())
                    && row.provider_ref.as_deref() == Some("primary")
            }));
        }
        if streamed {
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
                (
                    "primary",
                    "model-a",
                    Some(if cached_handoff { 15 } else { 100 }),
                    Some(if cached_handoff { 2 } else { 10 }),
                    false,
                )
            );
            assert_eq!(
                (
                    usage[1].0.as_str(),
                    usage[1].1.as_str(),
                    usage[1].2,
                    usage[1].3,
                    usage[1].5
                ),
                (
                    "primary",
                    "model-b",
                    Some(if cached_handoff { 12 } else { 50 }),
                    Some(5),
                    true,
                )
            );
            assert!((usage[0].4.unwrap() - rows[0].usage.cost_usd).abs() < 1e-12);
            assert!((usage[1].4.unwrap() - terminal.usage.cost_usd).abs() < 1e-12);
        }
        if missing_top_output {
            assert!(goal.pending_call_id.is_none() && goal.pending_call_epoch.is_none());
            assert_eq!(
                fixture.task().await.execution_epoch,
                fixture.scope.execution_epoch() + 1
            );
            let (reopened_tracker, _) = real_goal_accounting(&fixture);
            let (tokens, cost, priced) = reopened_tracker
                .get_strict_usage_totals_for_task_with_pricing(fixture.scope.task_id())
                .unwrap();
            assert_eq!(tokens, 165);
            assert!(priced);
            assert!((cost - 0.00029).abs() < 1e-12);

            let reopened_store = Arc::new(
                SqliteTaskStore::new(fixture.driver.control_db.parent().unwrap()).unwrap(),
            );
            let reopened_goal = reopened_store
                .get_goal_task(fixture.scope.task_id())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                reopened_goal.accounting_state,
                GoalAccountingState::OutcomeUnknown
            );
            assert!(
                reopened_goal.pending_call_id.is_none()
                    && reopened_goal.pending_call_epoch.is_none()
            );
            let resumed = GoalRuntime::new(reopened_store)
                .submit(
                    &settings,
                    ingress,
                    fixture.driver.clone(),
                    GoalCommand::Resume { response: None },
                )
                .await
                .unwrap();
            let (response, request) = resumed.into_parts();
            let GoalResponse::Terminal(terminal) = response else {
                panic!("expected terminal Goal, got {response:?}");
            };
            assert_eq!(terminal.task_id, fixture.scope.task_id());
            assert_eq!(terminal.status, TaskStatus::Failed);
            assert_eq!(
                terminal.accounting_state,
                GoalAccountingState::OutcomeUnknown
            );
            assert_eq!(
                terminal.execution_epoch,
                fixture.scope.execution_epoch() + 1
            );
            assert!(terminal.token_limit.is_none() && terminal.cost_limit_usd.is_none());
            assert!(!terminal.resumable && request.is_none());
            assert_eq!(fixture.steps(), steps);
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
    let result = fixture
        .runtime
        .execution_engine(factory)
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await;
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
    let result = fixture
        .runtime
        .execution_engine(factory)
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await;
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
    let result = fixture
        .runtime
        .execution_engine(factory)
        .run(
            &host_settings(&fixture.config),
            fixture.request.take().unwrap(),
        )
        .await;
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

    let error = match host
        .acquire_execution(&host_settings(&config), submission, &scope)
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

    let error = match host
        .acquire_execution(&host_settings(&config), submission, &scope)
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
async fn start_hands_off_the_same_epoch_when_projection_observes_updated_limits() {
    use zeroclaw_commands::goal::{GoalBudgetLimits, GoalBudgetSelection};

    let directory = tempfile::TempDir::new().unwrap();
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
        .acquire_execution(&host_settings(&invalid), request)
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
        .acquire_execution(&acquisition_settings, request)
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
    let controller = GoalController::new(store as Arc<dyn GoalTaskRegistry>);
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
    let colliding_start = host
        .submit(
            &host_settings(&config),
            colliding_ingress.clone(),
            recording_driver(&colliding_ingress),
            GoalCommand::Start {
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
        GoalResponse::Status(started)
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

    let execution = host
        .acquire_execution(&host_settings(&config), submission, &scope)
        .await
        .unwrap();
    assert!(
        !driver.reconnect_is_allowed(),
        "the execution lease must replace the released admission lease"
    );
    drop(execution);
    assert!(driver.reconnect_is_allowed());
}
