//! Cancellation ownership between a durable admission and worker registration.

use super::*;

/// Process-local responsibility for one unlaunched epoch, not lifecycle state.
/// Only the registry's exact task/session/epoch predicates authorize cleanup.
pub(in crate::control) struct GoalLaunchGuard {
    engine: Arc<GoalExecutionEngine>,
    scope: Option<GoalExecutionScope>,
    failure: bool,
    pause_reason: GoalPauseReason,
    admission: Option<GoalExecutionAdmission>,
    custody: Option<OwnedRwLockReadGuard<()>>,
}

impl GoalLaunchGuard {
    pub(super) fn new(
        engine: Arc<GoalExecutionEngine>,
        admission: Option<GoalExecutionAdmission>,
        custody: Option<OwnedRwLockReadGuard<()>>,
    ) -> Self {
        Self {
            engine,
            scope: None,
            failure: false,
            pause_reason: GoalPauseReason::ExternalDependency,
            admission,
            custody,
        }
    }

    /// Arm only for the exact epoch whose admission CAS returned Applied.
    pub(in crate::control) fn arm(&mut self, scope: GoalExecutionScope) {
        self.scope = Some(scope);
    }

    pub(in crate::control) fn scope(&self) -> Option<&GoalExecutionScope> {
        self.scope.as_ref()
    }

    /// Move responsibility into an awaited handoff so cancelling that future
    /// settles it even when its caller retains the surrounding submission.
    pub(super) fn take(&mut self) -> Self {
        Self {
            engine: self.engine.clone(),
            scope: self.scope.take(),
            failure: self.failure,
            pause_reason: self.pause_reason,
            admission: self.admission.take(),
            custody: self.custody.take(),
        }
    }

    pub(super) fn failed(&mut self) {
        self.failure = true;
    }

    pub(super) fn pausing(&mut self, reason: GoalPauseReason) {
        self.pause_reason = reason;
    }

    pub(super) fn settled(&mut self) {
        self.scope.take();
        self.admission.take();
        self.custody.take();
    }

    pub(super) fn take_unarmed_custody(&mut self) -> Option<OwnedRwLockReadGuard<()>> {
        if self.scope.is_none() {
            self.custody.take()
        } else {
            None
        }
    }

    /// Keep the fallback armed until a durable transition, or a verified
    /// competing winner, settles this unlaunched epoch.
    pub(in crate::control) async fn reconcile(&mut self) -> Result<()> {
        if let Some(scope) = self.scope() {
            settle_scope(self.engine.as_ref(), scope, self.failure, self.pause_reason).await?;
        }
        self.scope.take();
        Ok(())
    }

    pub(in crate::control) async fn settle_failure(
        &mut self,
        error: anyhow::Error,
    ) -> anyhow::Error {
        // Set the classification before awaiting: cancellation must not turn
        // a known admission failure into a resumable dependency pause.
        self.failed();
        match self.reconcile().await {
            Ok(()) => error,
            Err(settlement) => {
                error.context(format!("settle Goal admission failure: {settlement:#}"))
            }
        }
    }
}

async fn settle_scope(
    engine: &GoalExecutionEngine,
    scope: &GoalExecutionScope,
    failure: bool,
    pause_reason: GoalPauseReason,
) -> Result<()> {
    // The write matches only this exact epoch, so it cannot replace a
    // competing winner. A failed read must not prevent it.
    // Pause must advance the epoch; at the ceiling, finish instead.
    let saturated = !failure && scope.execution_epoch() == i64::MAX;
    let transition = if failure || saturated {
        engine
            .registry
            .finish_session_goal(
                scope.task_id(),
                scope.session_id(),
                scope.execution_epoch(),
                TaskStatus::Failed,
                Some("executor_start_failed".into()),
            )
            .await
    } else {
        engine
            .registry
            .pause_session_goal(
                scope.task_id(),
                scope.session_id(),
                scope.execution_epoch(),
                GoalPauseState {
                    reason: pause_reason,
                    description: None,
                    blockers: Vec::new(),
                },
            )
            .await
    };
    let transition = if saturated {
        transition.context("Goal cleanup pause cannot advance a saturated execution epoch")
    } else {
        transition
    };
    if matches!(transition, Ok(GoalTransitionResult::Applied)) {
        return Ok(());
    }
    // Only a successful read can prove that another transition won.
    match (transition, engine.exact_running_task_or_fenced(scope).await) {
        (_, Ok(None)) => Ok(()),
        (Ok(_), Ok(Some(_))) => {
            anyhow::bail!("Goal unlaunched epoch cleanup lost its execution fence")
        }
        (Ok(_), Err(read_error)) => Err(read_error).context("failed to recheck Goal lifecycle"),
        (Err(write_error), Ok(Some(_))) => Err(write_error),
        (Err(write_error), Err(read_error)) => {
            Err(write_error.context(format!("failed to recheck Goal lifecycle: {read_error:#}")))
        }
    }
}

impl Drop for GoalLaunchGuard {
    fn drop(&mut self) {
        let Some(scope) = self.scope.take() else {
            return;
        };
        let engine = self.engine.clone();
        let admission = self.admission.take();
        let custody = self.custody.take();
        let failure = self.failure;
        let pause_reason = self.pause_reason;
        zeroclaw_spawn::spawn!(async move {
            // Keep restart admission until this unlaunched epoch is settled.
            // A competing fence is authoritative; never overwrite its winner.
            let result = settle_scope(engine.as_ref(), &scope, failure, pause_reason).await;
            if result.is_err() {
                zeroclaw_log::record!(
                    ERROR,
                    zeroclaw_log::Event::new(module_path!(), zeroclaw_log::Action::Note)
                        .with_attrs(serde_json::json!({"error_key": "goal_launch_cleanup_failed"})),
                    "Goal unlaunched epoch cleanup could not be persisted"
                );
            }
            drop(admission);
            drop(custody);
        });
    }
}
