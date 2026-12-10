//! Engine-level ordering checks for asynchronous accounting recovery.

use super::*;
use crate::accounting::{
    GoalOperationAccounting, GoalOperationGuard, GoalOperationRequest, GoalOperationSettlement,
    GoalUnsettledOperation,
};
use crate::task::{GoalDispatchStart, GoalTaskRecord, TaskContinuationContext};
use std::sync::Mutex;

type Events = Arc<Mutex<Vec<&'static str>>>;

#[tokio::test]
async fn session_quiescence_preserves_the_original_drain_error() {
    let make = || GoalSessionQuiescence {
        scope: GoalExecutionScope::new("task", "session", 1).unwrap(),
        drain: GoalLifecycleDrain {
            response: None,
            failure_notice: None,
            error: Some(anyhow::Error::msg("fixture drain failure")),
        },
        notice_in_flight: false,
    };
    let mut quiescence = make();
    assert!(quiescence.has_error());
    assert_eq!(
        quiescence.take_error().unwrap().to_string(),
        "fixture drain failure"
    );
    assert!(!quiescence.has_error());
    quiescence.deliver_notice().await.unwrap();
    assert_eq!(
        make().deliver_notice().await.unwrap_err().to_string(),
        "fixture drain failure"
    );
}

#[tokio::test]
async fn restart_writer_cannot_deadlock_a_new_admission_holding_a_session_lease() {
    let gate = GoalExecutionRestartGate::new();
    let existing = gate.barrier.clone().read_owned().await;
    let barrier = gate.barrier.clone();
    let writer = zeroclaw_spawn::spawn!(async move { barrier.write_owned().await });
    tokio::task::yield_now().await;
    assert!(
        gate.barrier.clone().try_read_owned().is_err(),
        "writer must already be queued"
    );
    let admission = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        gate.admit(&GoalCommand::Resume { response: None }),
    )
    .await;
    drop(existing);
    drop(writer.await.unwrap());
    assert!(
        matches!(admission, Ok(Err(_))),
        "admission must refuse without waiting for the writer"
    );
}

struct RecordingAccountant(Events, Option<GoalAccountingFailure>);

#[async_trait::async_trait]
impl GoalOperationAccounting for RecordingAccountant {
    async fn admit(&self, _: GoalOperationRequest) -> Result<()> {
        unreachable!("this test does not admit provider work")
    }
    fn admission_guard(&self) -> Result<GoalOperationGuard> {
        unreachable!("this test does not admit provider work")
    }
    async fn begin_dispatch(&self) -> Result<GoalDispatchStart> {
        unreachable!("this test does not dispatch")
    }
    async fn settle(&self, _: GoalOperationSettlement) -> Result<()> {
        unreachable!("this test observes quiescence")
    }
    async fn release_unstarted(&self) -> Result<()> {
        unreachable!("this test observes quiescence")
    }
    async fn pricing_complete(&self) -> Result<bool> {
        unreachable!("the fixture has no cost limit")
    }
    async fn quiesce(&self) {
        tokio::task::yield_now().await;
        self.0.lock().unwrap().push("quiesce");
    }
    fn unsettled_failure(&self) -> Option<GoalAccountingFailure> {
        if self.1.is_some() {
            self.0.lock().unwrap().push("failure");
        }
        self.1.clone()
    }
}

struct UnusedFactory;

impl GoalOperationAccountingFactory for UnusedFactory {
    fn for_scope(&self, _: GoalExecutionScope) -> Arc<dyn GoalOperationAccounting> {
        unreachable!("the test supplies its accountant directly")
    }
}

struct RecordingRegistry(Events);

#[async_trait::async_trait]
impl GoalTaskRegistry for RecordingRegistry {
    async fn get_goal_task(&self, task_id: &str) -> Result<Option<GoalTaskRecord>> {
        self.0.lock().unwrap().push("read");
        Ok(Some(GoalTaskRecord {
            task_id: task_id.to_owned(),
            ..GoalTaskRecord::default()
        }))
    }

    async fn latest_active_goal_for_agent(&self, _: &str) -> Result<Option<TaskRecord>> {
        unreachable!()
    }
    async fn latest_active_goal_for_context(
        &self,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<Option<TaskRecord>> {
        unreachable!()
    }
    async fn latest_active_goal_id_for_context(
        &self,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<Option<String>> {
        unreachable!()
    }
    async fn update_goal_limits(&self, _: &str, _: Option<u64>, _: Option<f64>) -> Result<()> {
        unreachable!()
    }
    async fn update_goal_pause(&self, _: &str, _: Option<GoalPauseState>) -> Result<()> {
        unreachable!()
    }
    async fn set_continuation_context(
        &self,
        _: &str,
        _: Option<TaskContinuationContext>,
    ) -> Result<()> {
        unreachable!()
    }
    async fn get_continuation_context(&self, _: &str) -> Result<Option<TaskContinuationContext>> {
        unreachable!()
    }
    async fn current_goal_for_session(&self, _: &str) -> Result<Option<TaskRecord>> {
        unreachable!()
    }
    async fn terminal_reason_for_session_goal(&self, _: &str, _: &str) -> Result<Option<String>> {
        unreachable!()
    }
    async fn create_or_replace_session_goal(
        &self,
        _: TaskRecord,
        _: GoalTaskRecord,
    ) -> Result<GoalTransitionResult> {
        unreachable!()
    }
    async fn begin_operation_dispatch(
        &self,
        _: &str,
        _: &str,
        _: i64,
        _: &str,
    ) -> Result<Option<GoalDispatchStart>> {
        unreachable!()
    }
    async fn pause_session_goal(
        &self,
        _: &str,
        _: &str,
        _: i64,
        _: GoalPauseState,
    ) -> Result<GoalTransitionResult> {
        unreachable!()
    }
    async fn resume_session_goal(
        &self,
        _: &str,
        _: &str,
        _: i64,
        _: u32,
        _: &str,
    ) -> Result<GoalTransitionResult> {
        unreachable!()
    }
    async fn finish_session_goal(
        &self,
        _: &str,
        _: &str,
        _: i64,
        status: TaskStatus,
        reason: Option<String>,
    ) -> Result<GoalTransitionResult> {
        assert_eq!(status, TaskStatus::Failed);
        assert_eq!(reason.as_deref(), Some("accounting_outcome_unknown"));
        self.0.lock().unwrap().push("fail");
        Ok(GoalTransitionResult::Applied)
    }
    async fn admit_pending_operation(
        &self,
        _: &str,
        _: &str,
        _: i64,
        _: &str,
    ) -> Result<GoalTransitionResult> {
        unreachable!()
    }
    async fn settle_pending_operation(
        &self,
        _: &str,
        _: &str,
        _: i64,
        _: &str,
        _: GoalAccountingState,
    ) -> Result<GoalTransitionResult> {
        unreachable!()
    }
    async fn update_session_goal_limits(
        &self,
        _: &str,
        _: &str,
        _: i64,
        _: Option<u64>,
        _: Option<f64>,
    ) -> Result<GoalTransitionResult> {
        unreachable!()
    }
    async fn delete_session_goal(&self, _: &str, _: &str, _: i64) -> Result<GoalTransitionResult> {
        unreachable!()
    }
}

#[tokio::test]
async fn engine_quiesces_before_accounting_classification() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let registry: Arc<dyn GoalTaskRegistry> = Arc::new(RecordingRegistry(Arc::clone(&events)));
    let engine = GoalExecutionEngine::new(GoalRuntime::new(registry), Arc::new(UnusedFactory));
    let accountant = RecordingAccountant(Arc::clone(&events), None);
    let scope = GoalExecutionScope::new("task", "session", 1).unwrap();

    engine
        .require_complete_accounting(&scope, &accountant, &mut None)
        .await
        .unwrap();
    assert_eq!(*events.lock().unwrap(), ["quiesce", "read"]);
    events.lock().unwrap().clear();

    let (reason, _) = engine
        .classify_operation_failure(
            &scope,
            &accountant,
            anyhow::Error::msg("provider failed"),
            "parent_operation_failed",
            "parent failed",
        )
        .await;
    assert_eq!(reason, "parent_operation_failed");
    assert_eq!(*events.lock().unwrap(), ["quiesce", "read"]);
    events.lock().unwrap().clear();

    let error = anyhow::Error::new(GoalAccountingFailure::incomplete(
        GoalAccountingState::OutcomeUnknown,
        true,
    ));
    let (reason, _) = engine
        .classify_operation_failure(
            &scope,
            &accountant,
            error,
            "parent_operation_failed",
            "parent failed",
        )
        .await;
    assert_eq!(reason, "accounting_outcome_unknown");
    assert_eq!(*events.lock().unwrap(), ["quiesce"]);
}

#[tokio::test]
async fn engine_surfaces_retained_settlement_failure_after_quiescence() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let registry: Arc<dyn GoalTaskRegistry> = Arc::new(RecordingRegistry(Arc::clone(&events)));
    let engine = GoalExecutionEngine::new(GoalRuntime::new(registry), Arc::new(UnusedFactory));
    let failure = GoalAccountingFailure::unsettled(
        GoalUnsettledOperation::Dispatched,
        "fixture ledger failure",
    );
    let accountant = RecordingAccountant(Arc::clone(&events), Some(failure.clone()));
    let scope = GoalExecutionScope::new("task", "session", 1).unwrap();

    let error = engine
        .require_complete_accounting(&scope, &accountant, &mut None)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), failure.to_string());
    // Failure classification checks the durable tool-pairing marker before
    // committing the terminal transition.
    assert_eq!(
        *events.lock().unwrap(),
        ["quiesce", "failure", "read", "fail"]
    );
    events.lock().unwrap().clear();

    let (reason, error) = engine
        .classify_operation_failure(
            &scope,
            &accountant,
            anyhow::Error::msg("provider failed"),
            "parent_operation_failed",
            "parent failed",
        )
        .await;
    assert_eq!(reason, "accounting_outcome_unknown");
    let text = format!("{error:#}");
    assert_eq!(text.matches("fixture ledger failure").count(), 1);
    assert_eq!(text.matches("provider failed").count(), 1);
    assert!(text.ends_with("parent failed: provider failed"));
    assert_eq!(*events.lock().unwrap(), ["quiesce", "failure"]);
}
