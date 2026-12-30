//! Deferred controls retain command intent, never a snapshot of live authority.
//! Matching boundary waiters are handed to a newly launched worker's checkpoint
//! so that queued controls precede its first operation.

use std::{fmt, sync::Weak};

use chrono::Utc;
use tokio::sync::oneshot;
use uuid::Uuid;

use super::super::{
    CurrentGoalFailure, GoalControlClass, GoalQueuedControl, classify_goal_control,
};
use super::*;
use crate::task::{GoalControlIntent, GoalControlIntentKind, GoalControlIntentSettlement};

/// Either an ordinary response, or an acknowledgement with an owned continuation.
#[derive(Debug)]
#[must_use = "publish the direct response or run the owned queued continuation"]
pub enum GoalControlAdmission {
    Direct(GoalExecutionSubmission),
    Queued {
        response: GoalResponse,
        deferred: GoalDeferredControl,
    },
}

/// The initial blocker of an admitted Resume, derived from its owned wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalResumeWait {
    PreviousGoalTurn,
    BusySession,
}

impl GoalControlAdmission {
    #[must_use]
    pub fn resume_wait(&self) -> Option<GoalResumeWait> {
        let Self::Queued {
            response: GoalResponse::Queued(GoalQueuedControl::Resume),
            deferred,
        } = self
        else {
            return None;
        };
        match deferred.resource.as_ref()? {
            WaitResource::Predecessor { .. } | WaitResource::Worker(_) => {
                Some(GoalResumeWait::PreviousGoalTurn)
            }
            WaitResource::Boundary { .. } => Some(GoalResumeWait::BusySession),
        }
    }
}

/// Audit-only abandonment; none of these reasons mutates Goal lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalControlAbandonReason {
    ControlDropped,
    DeliveryFailed,
    ConnectionClosed,
}

impl GoalControlAbandonReason {
    const fn token(self) -> &'static str {
        match self {
            Self::ControlDropped => "control_dropped",
            Self::DeliveryFailed => "delivery_failed",
            Self::ConnectionClosed => "connection_closed",
        }
    }
}

pub(super) struct PendingBoundary {
    checkpoint: GoalParentTurnCheckpoint,
    handoff: Option<EpochHandoff>,
}

#[cfg(test)]
impl From<GoalParentTurnCheckpoint> for PendingBoundary {
    fn from(checkpoint: GoalParentTurnCheckpoint) -> Self {
        Self {
            checkpoint,
            handoff: None,
        }
    }
}

type WorkerTicket = Result<GoalDeferredControlTicket, GoalCheckpointRegistrationError>;

struct EpochHandoff {
    task_id: String,
    execution_epoch: i64,
    sender: oneshot::Sender<WorkerTicket>,
}

enum WaitResource {
    Worker(GoalDeferredControlTicket),
    Boundary {
        checkpoint: GoalParentTurnCheckpoint,
        settle_predecessor: bool,
        handoff: Option<oneshot::Receiver<WorkerTicket>>,
    },
    Predecessor {
        scope: GoalExecutionScope,
        checkpoint: GoalParentTurnCheckpoint,
    },
}

/// A queued control waiting without command serialization. The surface owns
/// this value in its tracked command task; dropping it abandons the audit intent.
#[must_use = "acknowledge and wait, or explicitly abandon this queued control"]
pub struct GoalDeferredControl {
    supervisor: Arc<GoalExecutionSupervisor>,
    driver: Arc<dyn GoalSessionDriver>,
    ingress: GoalIngressContext,
    command: Option<GoalCommand>,
    guard: IntentGuard,
    resource: Option<WaitResource>,
    custody: Option<OwnedRwLockReadGuard<()>>,
}

impl fmt::Debug for GoalDeferredControl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GoalDeferredControl")
            .field("kind", &self.command.as_ref().map(classify_goal_control))
            .finish_non_exhaustive()
    }
}

/// Boundary reached with a freshly validated command lease. Commit takes live
/// settings again; waiting never turns an earlier grant into durable authority.
#[must_use = "commit using live settings or abandon the owned control"]
pub struct GoalDeferredReady {
    control: GoalDeferredControl,
    lease: Option<GoalSessionLease>,
    boundary: Option<GoalTurnBoundary>,
}

impl fmt::Debug for GoalDeferredReady {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GoalDeferredReady")
            .field("control", &self.control)
            .finish_non_exhaustive()
    }
}

/// Transition-only result. The surface must publish Started/Resumed before
/// release, then drain and launch through the supervisor's existing handoff.
#[must_use = "publish the required lifecycle response, then release and finish the handoff"]
pub struct GoalDeferredCommit {
    control: GoalDeferredControl,
    submission: GoalExecutionSubmission,
    boundary: Option<GoalTurnBoundary>,
}

impl fmt::Debug for GoalDeferredCommit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GoalDeferredCommit")
            .field("response", self.submission.response())
            .finish_non_exhaustive()
    }
}

/// A wait ended before it could obtain live command authority. `response`
/// returns [`GoalResponse::Stale`] without projecting durable Goal state.
/// Use [`Self::registration_error`] for a typed rejection even if
/// settling the rejected intent also fails.
#[derive(Debug)]
pub struct GoalDeferredClosed {
    cause: anyhow::Error,
}

impl GoalDeferredClosed {
    pub fn response(&self) -> &GoalResponse {
        &GoalResponse::Stale
    }

    /// The typed registration rejection, if the deferred wait ended with one.
    pub fn registration_error(&self) -> Option<GoalCheckpointRegistrationError> {
        self.cause.downcast_ref().copied()
    }
}

impl fmt::Display for GoalDeferredClosed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(rejection) = self.registration_error() {
            return fmt::Display::fmt(&rejection, formatter);
        }
        formatter.write_str("Goal deferred control closed before admission")
    }
}

impl std::error::Error for GoalDeferredClosed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

fn ticket_exhaustion_settlement() -> GoalControlIntentSettlement {
    GoalControlIntentSettlement::Abandoned {
        reason: "checkpoint_ticket_sequence_exhausted".into(),
    }
}

/// Only audit settlement is owned here; canonical task state is never inferred
/// from this guard or read back from the intent table.
struct IntentGuard {
    registry: Arc<dyn GoalTaskRegistry>,
    intent: GoalControlIntent,
    open: bool,
    cleanup: Option<(Weak<GoalExecutionSupervisor>, String, Uuid)>,
    drop_reason: GoalControlAbandonReason,
    /// Retain the canonical outcome across projection and audit awaits.
    decision: Option<GoalControlIntentSettlement>,
}

impl IntentGuard {
    async fn settle(&mut self, settlement: GoalControlIntentSettlement) -> Result<()> {
        self.decision = Some(settlement.clone());
        self.registry
            .settle_control_intent(&self.intent.intent_id, settlement)
            .await?;
        // Stale/Missing can mean another owner already settled/deleted the row.
        // Neither permits overwriting it or claiming a lifecycle transition.
        self.open = false;
        Ok(())
    }
}

impl Drop for IntentGuard {
    fn drop(&mut self) {
        if !self.open && self.cleanup.is_none() {
            return;
        }
        let registry = self.registry.clone();
        let intent_id = self.intent.intent_id.clone();
        let open = self.open;
        let settlement =
            self.decision
                .take()
                .unwrap_or_else(|| GoalControlIntentSettlement::Abandoned {
                    reason: self.drop_reason.token().into(),
                });
        let cleanup = self.cleanup.take();
        zeroclaw_spawn::spawn!(async move {
            if open
                && registry
                    .settle_control_intent(&intent_id, settlement)
                    .await
                    .is_err()
            {
                // Keep the row unresolved for boot reconciliation. Drop cannot
                // report success or safely reveal arbitrary backend error text.
                zeroclaw_log::record!(ERROR,
                    zeroclaw_log::Event::new(module_path!(), zeroclaw_log::Action::Note)
                        .with_attrs(serde_json::json!({"error_key": "goal_control_intent_settlement_failed"})),
                    "Goal control intent settlement could not be persisted");
            }
            if let Some((supervisor, session, generation)) = cleanup
                && let Some(supervisor) = supervisor.upgrade()
            {
                supervisor
                    .remove_pending_boundary(&session, generation)
                    .await;
            }
        });
    }
}

impl GoalExecutionSupervisor {
    /// Admit a normal control at an operation/ordinary-turn boundary, or keep
    /// existing immediate and read-only behavior. Queue acknowledgement follows
    /// durable intent recording and registration, never precedes them.
    ///
    /// A retired supervisor returns [`super::GoalSupervisorRetired`] before
    /// admission has any effects. The adapter must select a current supervisor
    /// before retrying the command.
    /// Build settings from the current canonical config for this command;
    /// queued controls retain intent, not these resolved settings.
    pub async fn admit_control(
        self: &Arc<Self>,
        settings: &GoalHostSettings<'_>,
        ingress: GoalIngressContext,
        driver: Arc<dyn GoalSessionDriver>,
        command: GoalCommand,
    ) -> Result<GoalControlAdmission> {
        let custody = self.enter_custody().await?;
        let GoalControlClass::Normal(kind) = classify_goal_control(&command) else {
            return self
                .submit_with_custody(settings, ingress, driver, command, custody)
                .await
                .map(GoalControlAdmission::Direct);
        };
        self.validate_settings(settings, &ingress)?;
        if !self.settings_scope_enabled(settings, &ingress)? {
            return Ok(GoalControlAdmission::Direct(self.execution_submission(
                GoalRuntimeSubmission {
                    response: GoalResponse::Disabled,
                    execution: None,
                    lease: None,
                },
                None,
                driver,
                ingress,
                GoalLaunchGuard::new(self.launches.clone(), None, Some(custody)),
                None,
                settings,
            )));
        }
        let mut custody = Some(custody);
        // Restart closes admission before collecting pending waiters. Keep its
        // read guard only through registration, never through the queued wait;
        // commit obtains a fresh guard after the live boundary is reached.
        let intake_admission = match &self.restart_gate {
            Some(gate) => gate.admit(&command).await?,
            None => None,
        };
        self.validate_settings(settings, &ingress)?;
        let submission = self
            .engine
            .runtime
            .host
            .submit(settings, ingress.clone(), driver.clone(), command.clone())
            .await?;
        self.validate_settings(settings, &ingress)?;
        let retry_guard = GoalLaunchGuard::new(self.launches.clone(), None, None);
        self.engine
            .runtime
            .retry_launch_cleanup(settings, &submission, &retry_guard, false)
            .await?;
        let (rejection, current) = self
            .engine
            .runtime
            .controller
            .preflight_normal(settings, &submission)
            .await?;
        self.validate_settings(settings, &ingress)?;
        if let Some(response) = rejection {
            let result = GoalRuntimeSubmission {
                response,
                execution: None,
                lease: submission.into_admission_lease(),
            };
            return Ok(GoalControlAdmission::Direct(self.execution_submission(
                result,
                None,
                driver,
                ingress,
                GoalLaunchGuard::new(self.launches.clone(), None, None),
                None,
                settings,
            )));
        }

        if matches!(command, GoalCommand::Resume { .. })
            && let Some(task) = current
                .as_ref()
                .filter(|task| task.status == TaskStatus::Paused)
            && let Some(scope) = self.scope_for_session(&ingress).await?
            && task.id == scope.task_id()
            && is_fenced_lifecycle_epoch(task, &scope)
            && !self.try_retire_clean_paused_worker(task, &scope).await?
        {
            // A paused row can precede the completion of its admitted worker.
            // Preserve the exact predecessor until accounting is classified
            // before allowing the Resume transition to advance the epoch.
            let mut guard = self
                .record_intent(settings, &ingress, &command, current.as_ref())
                .await?;
            let (checkpoint, _) = self.register_pending_boundary(&ingress, &mut guard).await;
            drop(submission);
            drop(intake_admission);
            return Ok(GoalControlAdmission::Queued {
                response: GoalResponse::Queued(kind),
                deferred: GoalDeferredControl {
                    supervisor: self.clone(),
                    driver,
                    ingress,
                    command: Some(command),
                    guard,
                    resource: Some(WaitResource::Predecessor { scope, checkpoint }),
                    custody,
                },
            });
        }

        let mut guard = None;
        if let Some(task) = current
            .as_ref()
            .filter(|task| task.status == TaskStatus::Running)
        {
            let scope = GoalExecutionScope::new(
                task.id.clone(),
                ingress.session_key().durable_id(),
                task.execution_epoch,
            )?;
            if self.owns_scope(&scope).await {
                let mut worker_guard = self
                    .record_intent(settings, &ingress, &command, current.as_ref())
                    .await?;
                match self.register_deferred_control(&scope).await {
                    Ok(Some(ticket)) => {
                        drop(submission);
                        let control = GoalDeferredControl {
                            supervisor: self.clone(),
                            driver,
                            ingress,
                            command: Some(command),
                            guard: worker_guard,
                            resource: Some(WaitResource::Worker(ticket)),
                            custody,
                        };
                        return Ok(GoalControlAdmission::Queued {
                            response: GoalResponse::Queued(kind),
                            deferred: control,
                        });
                    }
                    Ok(None) => guard = Some(worker_guard),
                    Err(rejection) => {
                        drop(submission);
                        return match worker_guard.settle(ticket_exhaustion_settlement()).await {
                            Ok(()) => Err(rejection.into()),
                            Err(cause) => Err(cause.context(rejection)),
                        };
                    }
                }
            }
        }

        let settle_predecessor = matches!(command, GoalCommand::Start { .. })
            && self
                .failed_predecessor_publication_unsettled(current.as_ref(), &ingress)
                .await;
        let boundary = if settle_predecessor {
            None
        } else {
            driver.try_turn_boundary(&ingress).await?
        };
        if let Some(boundary) = boundary {
            if let Some(guard) = guard {
                // Worker closure raced registration. Reuse the exact audit
                // binding rather than create another intent or apply blindly.
                let lease = submission
                    .into_admission_lease()
                    .context("Goal command lease missing")?;
                let ready = GoalDeferredReady {
                    control: GoalDeferredControl {
                        supervisor: self.clone(),
                        driver,
                        ingress,
                        command: Some(command),
                        guard,
                        resource: None,
                        custody,
                    },
                    lease: Some(lease),
                    boundary: Some(boundary),
                };
                drop(intake_admission);
                return ready
                    .commit(settings)
                    .await
                    .map(|commit| GoalControlAdmission::Direct(commit.into_direct()));
            }
            let previous = self.scope_for_session(&ingress).await?;
            self.validate_settings(settings, &ingress)?;
            let mut launch_guard =
                GoalLaunchGuard::new(self.launches.clone(), intake_admission, custody.take());
            let result = self
                .engine
                .runtime
                .apply_submission(
                    settings,
                    submission,
                    SubmissionGuards::direct(&mut launch_guard),
                )
                .await?;
            return Ok(GoalControlAdmission::Direct(self.execution_submission(
                result,
                previous,
                driver,
                ingress,
                launch_guard,
                Some(boundary),
                settings,
            )));
        }

        let mut guard = match guard {
            Some(guard) => guard,
            None => {
                self.record_intent(settings, &ingress, &command, current.as_ref())
                    .await?
            }
        };
        let (checkpoint, handoff) = self.register_pending_boundary(&ingress, &mut guard).await;
        drop(submission);
        Ok(GoalControlAdmission::Queued {
            response: GoalResponse::Queued(kind),
            deferred: GoalDeferredControl {
                supervisor: self.clone(),
                driver,
                ingress,
                command: Some(command),
                guard,
                resource: Some(WaitResource::Boundary {
                    checkpoint,
                    settle_predecessor,
                    handoff,
                }),
                custody,
            },
        })
    }

    /// Register an ordinary-boundary wait and, when epoch-bound, a worker handoff.
    async fn register_pending_boundary(
        self: &Arc<Self>,
        ingress: &GoalIngressContext,
        guard: &mut IntentGuard,
    ) -> (
        GoalParentTurnCheckpoint,
        Option<oneshot::Receiver<WorkerTicket>>,
    ) {
        let checkpoint = GoalParentTurnCheckpoint::new();
        let session = ingress.session_key().durable_id();
        let (handoff, receiver) = match (
            &guard.intent.kind,
            &guard.intent.task_id,
            guard.intent.expected_epoch,
        ) {
            (
                GoalControlIntentKind::Pause
                | GoalControlIntentKind::SetBudget { .. }
                | GoalControlIntentKind::SetObjective,
                Some(task_id),
                Some(execution_epoch),
            ) => {
                let (sender, receiver) = oneshot::channel();
                (
                    Some(EpochHandoff {
                        task_id: task_id.clone(),
                        execution_epoch,
                        sender,
                    }),
                    Some(receiver),
                )
            }
            _ => (None, None),
        };
        self.pending_boundaries
            .lock()
            .await
            .entry(session.clone())
            .or_default()
            .push(PendingBoundary {
                checkpoint: checkpoint.clone(),
                handoff,
            });
        guard.cleanup = Some((Arc::downgrade(self), session, checkpoint.generation()));
        (checkpoint, receiver)
    }

    pub(super) async fn hand_off_pending_boundaries(
        &self,
        scope: &GoalExecutionScope,
        worker: &GoalParentTurnCheckpoint,
    ) {
        let mut pending = self.pending_boundaries.lock().await;
        let Some(entries) = pending.get_mut(scope.session_id()) else {
            return;
        };
        let mut retained = Vec::with_capacity(entries.len());
        for mut entry in std::mem::take(entries) {
            let matches = entry.handoff.as_ref().is_some_and(|handoff| {
                handoff.task_id == scope.task_id()
                    && handoff.execution_epoch == scope.execution_epoch()
            });
            if matches && let Some(handoff) = entry.handoff.take() {
                match worker.register_control() {
                    Err(GoalCheckpointRegistrationError::Closed) => entry.checkpoint.close(),
                    result => {
                        let _ = handoff.sender.send(result);
                    }
                }
            } else {
                retained.push(entry);
            }
        }
        *entries = retained;
        if entries.is_empty() {
            pending.remove(scope.session_id());
        }
    }

    async fn record_intent(
        &self,
        settings: &GoalHostSettings<'_>,
        ingress: &GoalIngressContext,
        command: &GoalCommand,
        current: Option<&TaskRecord>,
    ) -> Result<IntentGuard> {
        let kind = match command {
            GoalCommand::Start { budget, paused, .. } => GoalControlIntentKind::Start {
                budget: *budget,
                paused: *paused,
            },
            GoalCommand::Resume { response } => GoalControlIntentKind::Resume {
                has_response: response.is_some(),
            },
            GoalCommand::Pause { immediate: false } => GoalControlIntentKind::Pause,
            GoalCommand::SetBudget(budget) => GoalControlIntentKind::SetBudget { budget: *budget },
            GoalCommand::SetObjective { .. } => GoalControlIntentKind::SetObjective,
            _ => bail!("non-normal Goal control cannot create an intent"),
        };
        let start = matches!(kind, GoalControlIntentKind::Start { .. });
        let intent = GoalControlIntent {
            intent_id: Uuid::new_v4().to_string(),
            session_id: ingress.session_key().durable_id(),
            task_id: if start {
                None
            } else {
                current.map(|task| task.id.clone())
            },
            expected_epoch: if start {
                None
            } else {
                current.map(|task| task.execution_epoch)
            },
            predecessor_task_id: if start {
                current.map(|task| task.id.clone())
            } else {
                None
            },
            kind,
            owner_pid: settings.owner_pid,
            owner_boot_id: settings.owner_boot_id.clone(),
            created_at: Utc::now().to_rfc3339(),
        };
        self.engine.registry.record_control_intent(&intent).await?;
        Ok(IntentGuard {
            registry: self.engine.registry.clone(),
            intent,
            open: true,
            cleanup: None,
            drop_reason: GoalControlAbandonReason::ControlDropped,
            decision: None,
        })
    }

    pub(super) async fn close_pending_boundaries(&self, session: Option<&str>) {
        let mut pending = self.pending_boundaries.lock().await;
        if let Some(session) = session {
            if let Some(checkpoints) = pending.remove(session) {
                for entry in checkpoints {
                    entry.checkpoint.close();
                }
            }
        } else {
            for (_, checkpoints) in pending.drain() {
                for entry in checkpoints {
                    entry.checkpoint.close();
                }
            }
        }
    }

    async fn remove_pending_boundary(&self, session: &str, generation: Uuid) {
        let mut pending = self.pending_boundaries.lock().await;
        if let Some(checkpoints) = pending.get_mut(session) {
            checkpoints.retain(|entry| entry.checkpoint.generation() != generation);
            if checkpoints.is_empty() {
                pending.remove(session);
            }
        }
    }
}

impl GoalDeferredControl {
    /// Label task-abort abandonment at the owning surface before its tracked
    /// wait. This neither snapshots authority nor cancels a running Goal.
    pub fn with_abandon_reason(mut self, reason: GoalControlAbandonReason) -> Self {
        self.guard.drop_reason = reason;
        self
    }

    /// Abandon an uncommitted control after acknowledgement/connection failure.
    /// Dropping this value releases its registered ticket or ordinary wait.
    pub async fn abandon(mut self, reason: GoalControlAbandonReason) -> Result<()> {
        self.guard.drop_reason = reason;
        self.guard
            .settle(GoalControlIntentSettlement::Abandoned {
                reason: reason.token().into(),
            })
            .await
    }

    /// Wait without retaining command serialization across ordinary-turn waits.
    /// A Worker ticket holds the worker at its boundary; a Boundary waiter never
    /// waits on the command lock while owning the ordinary foreground permit.
    /// A boundary waiter can transfer to a worker ticket when its epoch launches.
    pub async fn wait(mut self) -> std::result::Result<GoalDeferredReady, GoalDeferredClosed> {
        let result = self.wait_for_lease().await;
        match result {
            Ok((lease, boundary)) => Ok(GoalDeferredReady {
                control: self,
                lease: Some(lease),
                boundary,
            }),
            Err(error) => {
                let rejection = error
                    .downcast_ref::<GoalCheckpointRegistrationError>()
                    .copied();
                let settlement = match &self.resource {
                    _ if rejection.is_some() => ticket_exhaustion_settlement(),
                    Some(WaitResource::Worker(_)) if error.is::<GoalCheckpointClosed>() => {
                        GoalControlIntentSettlement::Superseded {
                            reason: "checkpoint_closed".into(),
                        }
                    }
                    _ => GoalControlIntentSettlement::Abandoned {
                        reason: "session_closed".into(),
                    },
                };
                if let Err(cause) = self.guard.settle(settlement).await {
                    return Err(GoalDeferredClosed {
                        cause: match rejection {
                            Some(rejection) => cause.context(rejection),
                            None => cause.context(error),
                        },
                    });
                }
                // This error path has no fresh host settings. Do not expose
                // a projection based on the settings from initial admission.
                drop(self.resource.take());
                Err(GoalDeferredClosed { cause: error })
            }
        }
    }

    async fn wait_for_lease(&mut self) -> Result<(GoalSessionLease, Option<GoalTurnBoundary>)> {
        let (checkpoint, mut handoff) = match self
            .resource
            .as_mut()
            .context("Goal deferred wait has no registration")?
        {
            WaitResource::Worker(_) => return self.wait_for_worker().await,
            WaitResource::Boundary {
                checkpoint,
                settle_predecessor,
                handoff,
            } => {
                let checkpoint = checkpoint.clone();
                if *settle_predecessor {
                    let session_id = self.ingress.session_key().durable_id();
                    tokio::select! {
                        biased;
                        () = checkpoint.wait_closed() => return Err(GoalCheckpointClosed.into()),
                        result = self.supervisor.settle_failed_predecessor(&session_id) => result?,
                    }
                }
                (checkpoint, handoff.take())
            }
            WaitResource::Predecessor { scope, checkpoint } => {
                let scope = scope.clone();
                let checkpoint = checkpoint.clone();
                let drain = tokio::select! {
                    biased;
                    () = checkpoint.wait_closed() => return Err(GoalCheckpointClosed.into()),
                    result = self.supervisor.drain_lifecycle_fence(&scope) => result?,
                };
                drain.deliver().await?;
                (checkpoint, None)
            }
        };

        loop {
            enum Next<T> {
                Handoff(Result<WorkerTicket, oneshot::error::RecvError>),
                Value(T),
            }
            let has_handoff = handoff.is_some();
            let next = tokio::select! {
                biased;
                () = checkpoint.wait_closed() => return Err(GoalCheckpointClosed.into()),
                ticket = async { match &mut handoff { Some(receiver) => receiver.await, None => std::future::pending().await } }, if has_handoff => Next::Handoff(ticket),
                lease = self.driver.bind(&self.ingress) => Next::Value(lease?),
            };
            let lease = match next {
                Next::Value(lease) => lease,
                Next::Handoff(Ok(ticket)) => {
                    self.resource = Some(WaitResource::Worker(ticket?));
                    self.guard.cleanup = None;
                    return self.wait_for_worker().await;
                }
                Next::Handoff(Err(_)) => {
                    handoff = None;
                    continue;
                }
            };
            self.validate_lease(&lease)?;
            if let Some(boundary) = self.driver.try_turn_boundary(&self.ingress).await? {
                // Custody and both leases are still held. Finish this
                // registration now rather than scheduling its removal on
                // Drop, which would make an idle supervisor look busy.
                if let Some((_, session, generation)) = self.guard.cleanup.as_ref() {
                    self.supervisor
                        .remove_pending_boundary(session, *generation)
                        .await;
                }
                self.guard.cleanup = None;
                if let Some(mut receiver) = handoff.take() {
                    receiver.close();
                    if let Ok(ticket) = receiver.try_recv() {
                        drop(ticket?);
                    }
                }
                return Ok((lease, Some(boundary)));
            }
            drop(lease);
            let has_handoff = handoff.is_some();
            let next = tokio::select! {
                biased;
                () = checkpoint.wait_closed() => return Err(GoalCheckpointClosed.into()),
                ticket = async { match &mut handoff { Some(receiver) => receiver.await, None => std::future::pending().await } }, if has_handoff => Next::Handoff(ticket),
                boundary = self.driver.await_turn_boundary(&self.ingress, &checkpoint) => Next::Value(boundary?),
            };
            match next {
                Next::Value(boundary) => drop(boundary),
                Next::Handoff(Ok(ticket)) => {
                    self.resource = Some(WaitResource::Worker(ticket?));
                    self.guard.cleanup = None;
                    return self.wait_for_worker().await;
                }
                Next::Handoff(Err(_)) => handoff = None,
            }
        }
    }

    async fn wait_for_worker(&mut self) -> Result<(GoalSessionLease, Option<GoalTurnBoundary>)> {
        let Some(WaitResource::Worker(ticket)) = self.resource.as_mut() else {
            bail!("Goal worker ticket missing");
        };
        ticket.wait_until_turn().await?;
        let lease = tokio::select! {
            biased;
            () = ticket.wait_closed() => return Err(GoalCheckpointClosed.into()),
            lease = self.driver.bind(&self.ingress) => lease?,
        };
        self.validate_lease(&lease)?;
        Ok((lease, None))
    }

    fn validate_lease(&self, lease: &GoalSessionLease) -> Result<()> {
        ensure!(
            lease.binding().session_key() == self.ingress.session_key()
                && self.driver.session_key() == self.ingress.session_key(),
            "Goal deferred binding does not match trusted ingress"
        );
        Ok(())
    }

    async fn binding_matches(&self) -> Result<bool> {
        let current = self
            .supervisor
            .engine
            .runtime
            .controller
            .current(&self.ingress, &self.guard.intent.session_id)
            .await?;
        Ok(match (&self.guard.intent.kind, current) {
            (GoalControlIntentKind::Start { .. }, Err(CurrentGoalFailure::Missing)) => {
                self.guard.intent.predecessor_task_id.is_none()
                    && self
                        .supervisor
                        .engine
                        .registry
                        .current_goal_for_session(&self.guard.intent.session_id)
                        .await?
                        .is_none()
            }
            (GoalControlIntentKind::Start { .. }, Ok(task)) => {
                task.status.is_terminal()
                    && self.guard.intent.predecessor_task_id.as_deref() == Some(task.id.as_str())
            }
            (kind, Ok(task)) => {
                self.guard.intent.task_id.as_deref() == Some(task.id.as_str())
                    && self.guard.intent.expected_epoch == Some(task.execution_epoch)
                    && match kind {
                        GoalControlIntentKind::Pause => task.status == TaskStatus::Running,
                        GoalControlIntentKind::Resume { .. } => task.status == TaskStatus::Paused,
                        GoalControlIntentKind::SetBudget { .. }
                        | GoalControlIntentKind::SetObjective => !task.status.is_terminal(),
                        GoalControlIntentKind::Start { .. } => false,
                    }
            }
            _ => false,
        })
    }

    async fn current_response(&self, lease: &GoalSessionLease) -> Result<GoalResponse> {
        self.validate_lease(lease)?;
        let controller = &self.supervisor.engine.runtime.controller;
        let intent = &self.guard.intent;
        let session = &intent.session_id;
        let task = match controller.current(&self.ingress, session).await? {
            Ok(task) => task,
            Err(failure) => return Ok(failure.into_response()),
        };
        let admitted_task = intent
            .task_id
            .as_deref()
            .or(intent.predecessor_task_id.as_deref());
        if admitted_task != Some(task.id.as_str()) {
            return Ok(GoalResponse::Stale);
        }
        if task.status.is_terminal() {
            controller
                .projection_response_for_current(
                    &self.ingress,
                    session,
                    &task,
                    GoalResponse::Terminal,
                )
                .await
        } else if task.status == TaskStatus::Paused {
            controller
                .projection_response_for_current(
                    &self.ingress,
                    session,
                    &task,
                    GoalResponse::AlreadyPaused,
                )
                .await
        } else if task.status == TaskStatus::Running {
            Ok(GoalResponse::AlreadyActive)
        } else {
            Ok(GoalResponse::Stale)
        }
    }
}

impl GoalDeferredReady {
    /// Set the audit-only abandonment reason after boundary acquisition.
    pub fn with_abandon_reason(mut self, reason: GoalControlAbandonReason) -> Self {
        self.control.guard.drop_reason = reason;
        self
    }

    /// Claim once and commit through the same driver lease. This performs no
    /// predecessor drain, successor launch or rebind. If audit persistence fails
    /// after Start/Resume commits, terminalize the unlaunched epoch, release command
    /// and turn ownership, attempt its notice, and mark GoalLaunchFailureReported.
    /// Build settings from the current canonical config after `wait` returns.
    pub async fn commit(mut self, settings: &GoalHostSettings<'_>) -> Result<GoalDeferredCommit> {
        let control = &mut self.control;
        let command = control
            .command
            .take()
            .context("Goal deferred command missing")?;
        control
            .supervisor
            .validate_settings(settings, &control.ingress)?;
        if !control
            .supervisor
            .settings_scope_enabled(settings, &control.ingress)?
        {
            control
                .guard
                .settle(GoalControlIntentSettlement::Superseded {
                    reason: "scope_disabled".into(),
                })
                .await?;
            let runtime_submission = GoalRuntimeSubmission {
                response: GoalResponse::Disabled,
                execution: None,
                lease: self.lease.take(),
            };
            let launch_guard = GoalLaunchGuard::new(
                control.supervisor.launches.clone(),
                None,
                control.custody.take(),
            );
            let submission = control.supervisor.execution_submission(
                runtime_submission,
                None,
                control.driver.clone(),
                control.ingress.clone(),
                launch_guard,
                None,
                settings,
            );
            return Ok(GoalDeferredCommit {
                control: self.control,
                submission,
                boundary: self.boundary.take(),
            });
        }
        let admission = match &control.supervisor.restart_gate {
            Some(gate) => match gate.admit(&command).await {
                Ok(admission) => admission,
                Err(error) => {
                    return match control
                        .guard
                        .settle(GoalControlIntentSettlement::Abandoned {
                            reason: "refused_admission".into(),
                        })
                        .await
                    {
                        Ok(()) => Err(error),
                        Err(cause) => Err(cause.context(error)),
                    };
                }
            },
            None => None,
        };
        control
            .supervisor
            .validate_settings(settings, &control.ingress)?;
        let claim = control
            .supervisor
            .engine
            .registry
            .claim_control_intent(&control.guard.intent.intent_id, &settings.owner_boot_id)
            .await?;
        let response = if claim != GoalTransitionResult::Applied {
            control
                .guard
                .settle(GoalControlIntentSettlement::Superseded {
                    reason: "claim_stale".into(),
                })
                .await?;
            Some(GoalResponse::Stale)
        } else if !settings.enabled() {
            control
                .guard
                .settle(GoalControlIntentSettlement::Superseded {
                    reason: "goal_disabled".into(),
                })
                .await?;
            Some(GoalResponse::Disabled)
        } else if !control.binding_matches().await? {
            control
                .guard
                .settle(GoalControlIntentSettlement::Superseded {
                    reason: "binding_changed".into(),
                })
                .await?;
            let lease = self
                .lease
                .as_ref()
                .context("Goal deferred command lease missing")?;
            Some(control.current_response(lease).await?)
        } else {
            None
        };
        let lease = self
            .lease
            .take()
            .context("Goal deferred command lease missing")?;
        let previous = control
            .supervisor
            .scope_for_session(&control.ingress)
            .await?;
        control
            .supervisor
            .validate_settings(settings, &control.ingress)?;
        let needs_audit = response.is_none();
        let mut launch_guard = GoalLaunchGuard::new(
            control.supervisor.launches.clone(),
            admission,
            control.custody.take(),
        );
        let runtime_submission = if let Some(response) = response {
            GoalRuntimeSubmission {
                response,
                execution: None,
                lease: Some(lease),
            }
        } else {
            match control
                .supervisor
                .engine
                .runtime
                .submit_bound(
                    settings,
                    control.ingress.clone(),
                    control.driver.clone(),
                    command,
                    lease,
                    SubmissionGuards {
                        launch: Some(&mut launch_guard),
                        decision: Some(&mut control.guard.decision),
                    },
                )
                .await
            {
                Ok(submission) => submission,
                Err(error) => {
                    drop(launch_guard);
                    if let Some(decision) = control.guard.decision.clone()
                        && let Err(audit) = control.guard.settle(decision).await
                    {
                        return Err(error
                            .context(format!("persist Goal control transition audit: {audit:#}")));
                    }
                    return Err(error);
                }
            }
        };
        // Own the durable admission before audit persistence can suspend.
        let mut submission = control.supervisor.execution_submission(
            runtime_submission,
            previous,
            control.driver.clone(),
            control.ingress.clone(),
            launch_guard,
            None,
            settings,
        );
        if needs_audit {
            let settlement = control.guard.decision.clone().unwrap_or_else(|| {
                GoalControlIntentSettlement::Superseded {
                    reason: "transition_not_applied".into(),
                }
            });
            if let Err(error) = control.guard.settle(settlement).await {
                let error = error.context("persist Goal control transition audit");
                if submission.launch_guard.scope().is_none() {
                    return Err(error);
                }
                submission.launch_guard.retain_primary(error);
                let cleanup = control
                    .supervisor
                    .fail_unlaunched_execution(&mut submission.launch_guard)
                    .await;
                // Release command/checkpoint/turn ownership before notice
                // reacquisition, while the guard still owns the primary.
                drop(submission._lease.take());
                drop(self.boundary.take());
                drop(control.resource.take());
                let failure_reported = match cleanup {
                    Ok(Some(notice)) => {
                        if let Err(secondary) = control
                            .supervisor
                            .publish_unlaunched_failure_notice(
                                notice,
                                control.driver.as_ref(),
                                &control.ingress,
                            )
                            .await
                        {
                            let primary = submission
                                .launch_guard
                                .take_primary()
                                .context("Goal audit failure lost its original cause")?;
                            // The marker means classified + attempted, not
                            // confirmed publication. Keep the actual cause.
                            return Err(anyhow::Error::new(GoalLifecycleSecondaryError {
                                primary,
                                secondary,
                            })
                            .context(GoalLaunchFailureReported));
                        }
                        true
                    }
                    Ok(None) => false,
                    Err(secondary) => {
                        let primary = submission
                            .launch_guard
                            .take_primary()
                            .context("Goal audit failure lost its original cause")?;
                        return Err(anyhow::Error::new(GoalLifecycleSecondaryError {
                            primary,
                            secondary,
                        }));
                    }
                };
                let primary = submission
                    .launch_guard
                    .take_primary()
                    .context("Goal audit failure lost its original cause")?;
                return Err(if failure_reported {
                    primary.context(GoalLaunchFailureReported)
                } else {
                    primary
                });
            }
        }
        Ok(GoalDeferredCommit {
            control: self.control,
            submission,
            boundary: self.boundary,
        })
    }
}

impl GoalDeferredCommit {
    pub fn response(&self) -> &GoalResponse {
        self.submission.response()
    }

    /// Release command and checkpoint/ordinary-turn ownership before any drain.
    pub fn release(mut self) -> GoalExecutionSubmission {
        drop(self.submission._lease.take());
        drop(self.boundary.take());
        drop(self.control.resource.take());
        self.submission
    }

    fn into_direct(mut self) -> GoalExecutionSubmission {
        self.submission.boundary = self.boundary.take();
        self.submission
    }
}
