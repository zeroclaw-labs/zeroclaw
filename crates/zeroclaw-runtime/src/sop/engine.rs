use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, bail};

use super::capability::SopCapabilityRegistry;
use super::load_sops;
use super::metrics::SopMetricsCollector;
use super::route::{self, NextStep, RouteCtx};
use super::rundata::RunData;
use super::schema;
use super::store::{
    ClaimToken, InMemoryRunStore, PersistedRun, ProposalRecord, ProposalStatus, RetentionPolicy,
    SopEventRecord, SopRunStore, StoreError,
};
use super::types::{
    DeterministicRunState, DeterministicSavings, FilesystemEventKind, Sop, SopAdmission,
    SopAdmissionPolicy, SopEvent, SopExecutionMode, SopExecutionWitness, SopPriority, SopRun,
    SopRunAction, SopRunStatus, SopRunSummary, SopStep, SopStepKind, SopStepResult, SopStepStatus,
    SopTrigger, SopTriggerSource,
};
use crate::calendar::{CALENDAR_NO_SHOW_TOPIC, CalendarNoShowEvent};
use crate::live_config_authority::AgentExecutionCapability;
use crate::ports::sop::LiveActionTurn;
use crate::security::{ContentSafety, new_marker_id};
use crate::sop::external_content::SopContentSafetyExt;
use serde_json::Value;
use zeroclaw_config::schema::SopConfig;

/// Only handing out an executable action or taking the task lease establishes
/// local ownership. Restoring a Running row does neither.
enum LocalDriver {
    // Standalone synchronous callers have no enclosing agent turn.
    Inline(Option<LiveActionTurn>),
    Headless,
}

impl LocalDriver {
    fn is_live(&self) -> bool {
        match self {
            Self::Inline(Some(turn)) => turn.is_live(),
            Self::Inline(None) | Self::Headless => true,
        }
    }
}

/// Central SOP orchestrator: loads SOPs, matches triggers, manages run lifecycle.
pub struct SopEngine {
    sops: Vec<Sop>,
    active_runs: HashMap<String, SopRun>,
    /// Completed/failed/cancelled runs (kept for status queries).
    finished_runs: Vec<SopRun>,
    config: SopConfig,
    run_counter: u64,
    /// Cumulative savings from deterministic execution.
    deterministic_savings: DeterministicSavings,
    /// Durable run-state store. Defaults to an ephemeral in-memory store
    /// (current behavior); `build_sop_engine` injects the configured backend.
    store: Arc<dyn SopRunStore>,
    /// Run-execution metrics collector. Per-engine fresh in `new()` (test
    /// isolation); `build_sop_engine` swaps in the process-shared collector.
    metrics: Arc<SopMetricsCollector>,
    /// Optional live run-change notifier. When present, every run mutation
    /// (admission, step advance, terminal finish) publishes the run's fresh
    /// summary so push surfaces (the Runs WebSocket) can forward it without
    /// polling. `None` in tests and any embedder that does not want a feed.
    run_notifier: Option<tokio::sync::broadcast::Sender<SopRunSummary>>,
    /// Deterministic capability registry for `kind = "capability"` SOP steps.
    capabilities: Arc<SopCapabilityRegistry>,
    /// Parked run IDs whose exec claim was
    /// deliberately KEPT because the parked snapshot could not be durably
    /// persisted (`persist_parked_snapshot_then_release_claim`'s fail-closed
    /// branch). `retry_pending_park_persists` retries these each maintenance
    /// tick, which renews the kept claim's lease as a side effect even while the
    /// retry keeps failing, so the reaper's expired-claim sweep never reclaims a
    /// claim standing in for a park that still is not durable. Cleared (and the
    /// claim released) once a later retry persists successfully.
    claims_pending_persist: std::collections::HashSet<String>,
    /// Approval broker: membership + quorum authorization wrapping the
    /// `resolve_gate` chokepoint.
    approval_broker: Arc<super::approval::ApprovalBroker>,
    /// A2: per-message dispatch idempotency for at-least-once transports. Maps a
    /// redelivery-stable `(sop_name, delivery key)` to the run that already started for
    /// it, so an AMQP broker redelivery of the same message (e.g. after a partial
    /// multi-SOP dispatch requeued the whole delivery) coalesces instead of starting a
    /// second run. Bounded FIFO (`DISPATCH_DEDUP_CAP`); the window need only outlast a
    /// broker redelivery, not persist forever, so it is in-memory like `finished_runs`.
    ///
    /// CONTRACT (best-effort): the delivery key derives from the AMQP `message-id`, so
    /// this is exactly-once ONLY when publishers set a UNIQUE `message-id` per logical
    /// message (the AMQP-recommended practice). That is the sole cross-redelivery-stable
    /// identity the broker exposes: `redelivered` is set for ANY requeue and the delivery
    /// tag changes across a redelivery, so neither can prove two deliveries are the same
    /// message. Under `message-id` REUSE (a publisher contract violation), a redelivery of
    /// a reused id can coalesce a genuinely distinct trigger into the wrong run and ACK it
    /// away: at-most-once, a dropped trigger. This is an accepted, documented limitation of
    /// keying on a publisher-controlled id; the safe direction elsewhere is always a
    /// duplicate run, never a silent drop, and a delivery with no `message-id` is never
    /// deduplicated. A requeue-free design (ACK every delivery, retry deferred SOPs
    /// in-process) would remove the redelivery and thus this dependency entirely - tracked
    /// as a follow-up, out of scope for the dedup window here.
    dispatch_dedup: std::collections::VecDeque<(String, String)>,
    /// Cross-producer active-run deduplication. Unlike `dispatch_dedup`, this
    /// key is semantic (for example `ghpr_owner/repo#42`) and two fresh
    /// producers may legitimately submit it at the same time. It coalesces
    /// only while the recorded run is active, so a later retry after a terminal
    /// failure is still allowed. Bounded FIFO; stale terminal entries are safe
    /// because lookup also checks `active_runs`.
    active_dispatch_dedup: std::collections::VecDeque<(String, String)>,
    /// Run IDs parked at a checkpoint whose denial tried to take the terminal
    /// path, but the terminal write failed after the run's exec claim was
    /// reacquired. The parked snapshot is already durable, so this set only
    /// renews the retained claim during maintenance; it must not release the
    /// claim until the operator retries to a durable outcome.
    claims_retained_after_terminal_rollback: std::collections::HashSet<String>,
    /// Process-local proof that the driver reached a supported cancellation
    /// boundary. The durable `CancelRequested` status remains the lifecycle
    /// source of truth; this set only distinguishes a still-running step from
    /// one whose driver exited at a safe boundary, so maintenance may retry a
    /// failed terminal write without cancelling work mid-step.
    cancellation_finalization_ready: std::collections::HashSet<String>,
    /// Process-local proof that a headless driver exhausted its bounded action
    /// budget and exited. The durable run remains `Running` with its claim held
    /// until maintenance can persist the terminal `Failed` transition. This set
    /// creates the safe-boundary fact; it does not duplicate durable run state.
    step_budget_finalization_ready: std::collections::HashSet<String>,
    /// Authority capability used to capture target admissions on executable
    /// actions. Unmanaged standalone engines leave this unset.
    execution_capability: Option<AgentExecutionCapability>,
    /// An inline action can be handed off to one exclusive headless task.
    /// Neither kind of driver ownership survives a restart.
    local_drivers: HashMap<String, LocalDriver>,
    /// Restoring or requesting a pause does not make us its driver. Observe
    /// the existing lease without renewing it until the driver parks or expires.
    observed_pauses: std::collections::HashSet<String>,
    /// Process-local retry ownership for runs no driver will ever advance
    /// whose first terminal write failed. Without it a transient store error
    /// leaves the run `Running` and claimed with nobody to write the terminal
    /// state again; maintenance consumes this map until the write lands. The
    /// durable run row stays the source of truth for status.
    pending_orphan_settlements: OrphanedRunSettlementQueue,
    /// Decision models by alias, consulted by dispatch for SOPs with a
    /// `[decision]` table. An SOP whose alias is absent resolves fail-closed.
    decision_models: HashMap<String, Arc<dyn zeroclaw_api::decision::DecisionModel>>,
    /// Store revision of the last record of each held run that this engine
    /// read or wrote. Every write is stamped one past it, so the store's
    /// revision guard refuses a write from a copy another writer (a second
    /// engine over the same store) has since moved on, instead of letting the
    /// older copy overwrite the record.
    run_revisions: parking_lot::Mutex<HashMap<String, u64>>,
    /// Identifies this engine as the writer of every run record it persists.
    /// Two engines that build identical state from the same revision then
    /// still write different records, so the store refuses the second write
    /// as a conflict instead of accepting it as a retry of the first.
    writer_id: String,
}

/// Cap on the in-memory per-message dispatch-dedup window (`SopEngine::dispatch_dedup`).
const DISPATCH_DEDUP_CAP: usize = 512;
/// Terminal writes retried while the driver is already at a safe cancellation boundary.
const CANCELLATION_FINALIZE_ATTEMPTS: usize = 3;

/// Composite dedup key: `sop_name` and the transport delivery key joined by a NUL, which
/// cannot appear in a SOP name, so distinct pairs never collide.
fn dispatch_dedup_composite(sop_name: &str, dedup_key: &str) -> String {
    format!("{sop_name}\u{0}{dedup_key}")
}

/// Outcome of one [`SopEngine::run_maintenance_tick`] pass, for
/// observability. All counts are 0 on a quiet tick.
#[derive(Debug, Default, Clone)]
pub struct MaintenanceSummary {
    /// Approval gates that hit their timeout this pass.
    pub timed_out: usize,
    /// Expired concurrency-claim leases reclaimed.
    pub reaped_claims: usize,
    /// Terminal runs pruned past the retention policy.
    pub pruned_runs: usize,
    /// Requested cancellations terminalized by a maintenance retry.
    pub finalized_cancellations: usize,
    /// Step-budget failures terminalized after an earlier store failure.
    pub finalized_step_budget_failures: usize,
    /// Runs no driver will ever advance (refused at a drained generation, or
    /// whose driver a reload aborted) terminalized on a retry after the first
    /// terminal write failed.
    pub settled_orphaned_runs: usize,
    /// Actions returned by approval-timeout handling.
    pub timeout_actions: Vec<SopRunAction>,
}

impl MaintenanceSummary {
    /// True when the pass did nothing (no timeouts, reaps, or prunes).
    pub fn is_empty(&self) -> bool {
        self.timed_out == 0
            && self.reaped_claims == 0
            && self.pruned_runs == 0
            && self.finalized_cancellations == 0
            && self.finalized_step_budget_failures == 0
            && self.settled_orphaned_runs == 0
    }
}

/// Why a run is waiting on a terminal write that no driver will ever make.
///
/// These are runs the engine still holds as active, with an execution
/// claim, but that nothing is left to advance. Each settles through the normal
/// claim-releasing terminal path; the kind only decides the terminal status and
/// the durable event that explains it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrphanedRunSettlement {
    /// The generation that started the run drained before a driver was
    /// admitted for it. Settled `Cancelled`: the work was withdrawn, not tried.
    DrainedBeforeAdmission,
    /// A reload aborted the run's driver mid-drive. Settled `Failed`: the step
    /// was underway and did not finish.
    DriverAborted,
    /// Recovery reserved an expired operator request. Its authority is
    /// limited to this store revision, including after a queue handoff.
    AbandonedPause { revision: u64 },
    /// Execution authority rejected the next step before its target ran.
    /// Settled `Cancelled`: the driver stopped without executing that step.
    ExecutionRejected,
}

#[derive(Clone)]
enum PendingSettlement {
    Driver(OrphanedRunSettlement),
    /// Retry exactly the cancellation based on our activation. Reloading and
    /// advancing a newer revision could cancel another writer's work.
    ActivationRollback(Arc<PersistedRun>),
}

/// Canonical pending terminal writes, retained across daemon generations.
/// Handles may be handed off, but only an engine mutates or retries entries.
#[derive(Clone, Default)]
pub struct OrphanedRunSettlementQueue {
    pending: Arc<parking_lot::Mutex<HashMap<String, PendingSettlement>>>,
    settlement: Arc<parking_lot::Mutex<()>>,
}

impl OrphanedRunSettlementQueue {
    /// Observe the shared gate while a test pauses an engine's durable read.
    #[cfg(any(test, feature = "test-util"))]
    pub fn settlement_in_progress_for_test(&self) -> bool {
        self.settlement.is_locked()
    }
}

/// A transition was refused because this engine's copy of the run was out of
/// date: another writer had advanced or finished the run. By the time this is
/// returned the engine has already adopted the stored record.
struct StaleRunCopy {
    run_id: String,
    local_step: Option<u32>,
    seen_revision: Option<u64>,
    stored_revision: u64,
    stored_status: SopRunStatus,
    stored_step: u32,
    /// First locally recorded result beyond the durable history when the
    /// intervening write requested a pause or cancellation of this exact attempt.
    /// Only the driver or its maintenance retry may commit it.
    finished_step: Option<SopStepResult>,
}

// Step output and its tool trace must stay out of error diagnostics.
impl std::fmt::Debug for StaleRunCopy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl std::fmt::Display for StaleRunCopy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let seen_revision = self.seen_revision.map_or_else(
            || crate::i18n::get_required_cli_string("cli-sop-run-copy-revision-unknown"),
            |r| r.to_string(),
        );
        f.write_str(&crate::i18n::get_required_cli_string_with_args(
            "cli-sop-run-copy-stale",
            &[
                ("run_id", self.run_id.as_str()),
                ("seen_revision", seen_revision.as_str()),
                ("stored_revision", &self.stored_revision.to_string()),
                ("status", &self.stored_status.to_string()),
                ("step", &self.stored_step.to_string()),
            ],
        ))
    }
}

impl std::error::Error for StaleRunCopy {}

impl StaleRunCopy {
    fn is_pause_of_current_attempt(&self) -> bool {
        self.stored_status == SopRunStatus::PauseRequested
            && self.local_step == Some(self.stored_step)
            && self.seen_revision.and_then(|r| r.checked_add(1)) == Some(self.stored_revision)
    }
}

/// Whether a transition was refused because the engine's copy of the run was
/// stale. The engine has already adopted the stored record, so a retry works
/// from current state.
pub fn err_is_stale_run_copy(err: &anyhow::Error) -> bool {
    err.is::<StaleRunCopy>()
}

/// A terminal write the store refused because it already holds newer state
/// for the run. Retrying the same write cannot succeed.
fn err_is_stale_terminal_write(err: &anyhow::Error) -> bool {
    err.downcast_ref::<TerminalPersistenceRetained>()
        .is_some_and(|retained| retained.source.is_stale_write())
}

#[derive(Debug)]
struct TerminalPersistenceRetained {
    run_id: String,
    source: StoreError,
}

impl std::fmt::Display for TerminalPersistenceRetained {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "terminal persistence failed for run {}; active run and admission claim remain retained: {}",
            self.run_id, self.source
        )
    }
}

impl std::error::Error for TerminalPersistenceRetained {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// True when `err` is the typed `TerminalPersistenceRetained` marker (a
/// terminal write failed and the run stayed active with its claim intact), as
/// opposed to any other fault. Lets a caller in another module or crate (e.g.
/// the gateway cancel endpoint) render it as retryable backpressure rather
/// than reporting the run as cancelled, without depending on the private
/// struct.
pub fn err_is_terminal_persistence_retained(err: &anyhow::Error) -> bool {
    err.is::<TerminalPersistenceRetained>()
}

#[derive(Debug)]
struct CancellationRequestPersistenceRetained {
    run_id: String,
    source: anyhow::Error,
}

impl std::fmt::Display for CancellationRequestPersistenceRetained {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cancellation request for run {} was not durably persisted; the run remains active: {}",
            self.run_id, self.source
        )
    }
}

impl std::error::Error for CancellationRequestPersistenceRetained {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// True when cancellation could not be durably persisted and the run remains
/// active with its admission claim intact. Covers both the initial
/// `CancelRequested` snapshot and the terminal `Cancelled` transition.
pub fn err_is_cancellation_persistence_retained(err: &anyhow::Error) -> bool {
    err.is::<TerminalPersistenceRetained>() || err.is::<CancellationRequestPersistenceRetained>()
}

/// Typed marker: a resume could not re-acquire an exec slot because the SOP's
/// per-SOP `max_concurrent` or the global `max_concurrent_total` is already
/// saturated. This is routine BACKPRESSURE, not a fault - kept distinct from a
/// store error so callers surface it as "at capacity, retry" (leaving the run
/// parked and re-resolvable) instead of logging it as a failure. It is the
/// signal that enforces the documented concurrency caps on the resume path: a
/// resume that would exceed them is refused rather than oversubscribed.
#[derive(Debug)]
struct ResumeAtCapacity {
    run_id: String,
    sop_name: String,
}

impl std::fmt::Display for ResumeAtCapacity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "run {} ({}) cannot resume yet: execution slots are full; it stays parked and re-resolvable once a slot frees",
            self.run_id, self.sop_name
        )
    }
}

impl std::error::Error for ResumeAtCapacity {}

/// True when `err` is the typed `ResumeAtCapacity` backpressure marker (an
/// over-cap resume was refused), as opposed to a store fault. Lets a caller in
/// another module or crate (e.g. `resolve_gate`, or the gateway resume endpoint)
/// render it as backpressure (HTTP 503) rather than a fault without depending on
/// the private struct.
pub fn err_is_resume_at_capacity(err: &anyhow::Error) -> bool {
    err.is::<ResumeAtCapacity>()
}

enum ActivePersistOutcome {
    Saved,
    CapacityFull,
    Failed,
    /// The store holds newer state than this engine's copy of the run.
    Stale,
}

enum ParkPersistOutcome {
    Released,
    CapacityFull,
    PersistFailed,
    /// The store holds newer state than this engine's copy of the run.
    Stale,
}

enum GateClearTransition {
    Active {
        // Boxed: `SopRunAction` is large; keeping it inline makes this the
        // dominant variant (clippy::large_enum_variant).
        action: Box<SopRunAction>,
        follow_up: Option<GateResolutionFollowUp>,
    },
    Terminal {
        status: SopRunStatus,
        reason: Option<String>,
        follow_up: Option<GateResolutionFollowUp>,
    },
}

enum GateResolutionFollowUp {
    StepSchemaReject {
        step: u32,
        phase: &'static str,
        reason: String,
    },
    StepSkipped {
        sop_name: String,
        step: u32,
        reason: String,
    },
}

/// A held execution-slot reservation from phase 1 of a start (`reserve_run_slot`),
/// awaiting phase 2 (`activate_reserved_run`) or release (`release_reservation`).
/// Carries the CAS claim that keeps the slot held so the AMQP multi-match batch path
/// can reserve every matched SOP before activating any of them.
pub(crate) struct StartReservation {
    run_id: String,
    claim: ClaimToken,
    sop: Sop,
    deterministic: bool,
    decided_mode: Option<SopExecutionMode>,
    decisions: std::collections::BTreeMap<u32, f64>,
}

impl StartReservation {
    /// The SOP this reservation holds a slot for.
    pub(crate) fn sop_name(&self) -> &str {
        &self.sop.name
    }

    /// Run the reserved SOP in `mode` instead of its authored mode. Set before
    /// activation, because activation already gates the first step.
    pub(crate) fn set_decided_mode(&mut self, mode: Option<SopExecutionMode>) {
        self.decided_mode = mode;
    }

    /// Conditional-part answers (step -> p(yes)) for this run, set before
    /// activation because activation dispatches step 1.
    pub(crate) fn set_decisions(&mut self, decisions: std::collections::BTreeMap<u32, f64>) {
        self.decisions = decisions;
    }
}

/// What an idempotent operator cancellation did. Returned by
/// `cancel_run_idempotent` so a caller (the gateway cancel endpoint) can
/// report success on both a fresh cancellation and a repeat request without
/// re-deriving the run's active/terminal state itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The run was parked with no work in flight and is now durably
    /// `Cancelled`.
    Cancelled,
    /// Cancellation was durably requested while a step was in flight. The run
    /// remains active and claimed until the driver reaches the next boundary.
    Requested,
    /// A prior request already left the run in `CancelRequested`.
    AlreadyRequested,
    /// The run had already reached a terminal state - previously cancelled,
    /// or it raced to normal completion/failure first. Reported as-is; no
    /// second cancellation or audit event was recorded.
    AlreadyTerminal(SopRunStatus),
}

impl SopEngine {
    /// Create a new engine with the given config. Call `reload()` to load SOPs.
    pub fn new(config: SopConfig) -> Self {
        Self {
            sops: Vec::new(),
            active_runs: HashMap::new(),
            finished_runs: Vec::new(),
            config,
            run_counter: 0,
            deterministic_savings: DeterministicSavings::default(),
            store: Arc::new(InMemoryRunStore::new()),
            metrics: Arc::new(SopMetricsCollector::new()),
            run_notifier: None,
            capabilities: Arc::new(SopCapabilityRegistry::with_builtins()),
            claims_pending_persist: std::collections::HashSet::new(),
            approval_broker: Arc::new(super::approval::ApprovalBroker::disabled()),
            dispatch_dedup: std::collections::VecDeque::new(),
            active_dispatch_dedup: std::collections::VecDeque::new(),
            claims_retained_after_terminal_rollback: std::collections::HashSet::new(),
            cancellation_finalization_ready: std::collections::HashSet::new(),
            step_budget_finalization_ready: std::collections::HashSet::new(),
            execution_capability: None,
            local_drivers: HashMap::new(),
            observed_pauses: std::collections::HashSet::new(),
            pending_orphan_settlements: OrphanedRunSettlementQueue::default(),
            decision_models: HashMap::new(),
            run_revisions: parking_lot::Mutex::new(HashMap::new()),
            writer_id: uuid::Uuid::new_v4().to_string(),
        }
    }

    /// Register decision models by alias (see [`super::decision`]).
    pub fn with_decision_models(
        mut self,
        models: HashMap<String, Arc<dyn zeroclaw_api::decision::DecisionModel>>,
    ) -> Self {
        self.decision_models.extend(models);
        self
    }

    /// The decision model an SOP selected by `alias`, if configured.
    pub fn decision_model(
        &self,
        alias: &str,
    ) -> Option<Arc<dyn zeroclaw_api::decision::DecisionModel>> {
        self.decision_models.get(alias).cloned()
    }

    /// Inject a durable run-state store (used by `build_sop_engine`). Default is
    /// an ephemeral in-memory store, so callers that don't set one keep today's
    /// behavior exactly.
    pub fn with_store(mut self, store: Arc<dyn SopRunStore>) -> Self {
        self.store = store;
        self
    }

    /// Inject the metrics collector. `build_sop_engine` passes the process-shared
    /// collector so the engine's completion metrics and the SOP tools' reports
    /// observe one set; the default per-engine collector keeps tests isolated.
    pub fn with_metrics(mut self, metrics: Arc<SopMetricsCollector>) -> Self {
        self.metrics = metrics;
        self
    }

    /// Attach a live run-change notifier. `build_sop_engine` wires the gateway's
    /// sender here so run transitions push to the Runs WebSocket. Returns the
    /// engine unchanged when never called (tests, headless embedders).
    pub fn with_run_notifier(mut self, tx: tokio::sync::broadcast::Sender<SopRunSummary>) -> Self {
        self.run_notifier = Some(tx);
        self
    }

    /// Subscribe to the live run-change feed if a notifier is attached. Each
    /// item is a fresh [`SopRunSummary`] for the run that just transitioned.
    pub fn subscribe_run_changes(&self) -> Option<tokio::sync::broadcast::Receiver<SopRunSummary>> {
        self.run_notifier.as_ref().map(|tx| tx.subscribe())
    }

    /// Publish a run's current summary on the notifier, if attached. A send
    /// error means no live subscribers; that is not a failure, so it is
    /// dropped. Marked `active` per the caller's chokepoint.
    fn notify_run(&self, run: &SopRun, active: bool) {
        if let Some(tx) = self.run_notifier.as_ref() {
            let _ = tx.send(SopRunSummary::from_run(run, active));
        }
    }

    /// Inject a deterministic capability registry. Tests and future daemon
    /// wiring can replace the built-ins without adding another execution path.
    pub fn with_capabilities(mut self, capabilities: Arc<SopCapabilityRegistry>) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Bind executable SOP actions to the daemon-owned authority. The binding
    /// must be installed before managed producers can create actions.
    pub fn with_execution_capability(
        mut self,
        execution_capability: AgentExecutionCapability,
    ) -> Self {
        self.execution_capability = Some(execution_capability);
        self
    }

    pub fn has_execution_capability(&self) -> bool {
        self.execution_capability.is_some()
    }

    /// Inject the approval broker;
    /// `build_sop_engine` replaces the default with the configured broker.
    pub fn with_approval_broker(mut self, broker: Arc<super::approval::ApprovalBroker>) -> Self {
        self.approval_broker = broker;
        self
    }

    /// The approval broker (membership + quorum authorization). Callers that must
    /// deliver an escalation to a policy's second route read it here.
    pub fn approval_broker(&self) -> Arc<super::approval::ApprovalBroker> {
        Arc::clone(&self.approval_broker)
    }

    /// Resolve a gate or deterministic checkpoint THROUGH the broker (membership +
    /// quorum), then its single transition owner.
    /// This is the entry point out-of-band surfaces (gateway / CLI / tools) should
    /// call so a `[sop.approval]` policy is enforced; with no policy it is exactly
    /// `resolve_gate` for a `WaitingApproval` run or the historical checkpoint
    /// resolver for a `PausedCheckpoint` run. The broker is cloned out first so it
    /// does not borrow `self` while `self` is mutated by the chokepoint.
    ///
    /// This shared entry point does **not** consume a resumed deterministic
    /// capability tail inline: the caller receives the resumed action and hands it
    /// to the shared async executor, which reacquires the engine lock once per
    /// capability. That is what lets an operator cancellation persist
    /// `CancelRequested` *between* post-checkpoint capabilities instead of blocking
    /// on the engine mutex until the whole tail has already run.
    ///
    /// A caller that genuinely owns an exclusive engine handle and must observe the
    /// fully-driven tail before returning wants [`Self::resolve_via_broker_inline`]
    /// instead — but note that no shared transport qualifies.
    pub fn resolve_via_broker(
        &mut self,
        run_id: &str,
        decision: super::approval::ApprovalDecision,
        principal: super::approval::ApprovalPrincipal,
    ) -> Result<super::approval::BrokerOutcome> {
        self.resolve_via_broker_inner(run_id, decision, principal, false)
    }

    /// Resolve through the broker and synchronously drive the resumed
    /// deterministic capability tail while the engine mutex is still held.
    ///
    /// ⚠️ Cancellation cannot interleave with a tail driven this way. Reserved for
    /// genuinely exclusive callers (single-owner engine handles and tests that
    /// assert on the fully-driven tail). Shared transports — admin HTTP,
    /// WebSocket, RPC, channels, and the `sop_approve` tool — must use
    /// [`Self::resolve_via_broker`], which defers the tail.
    pub fn resolve_via_broker_inline(
        &mut self,
        run_id: &str,
        decision: super::approval::ApprovalDecision,
        principal: super::approval::ApprovalPrincipal,
    ) -> Result<super::approval::BrokerOutcome> {
        self.resolve_via_broker_inner(run_id, decision, principal, true)
    }

    /// Explicit alias for [`Self::resolve_via_broker`], kept for call sites that
    /// want the deferral to be obvious at the point of use.
    pub fn resolve_via_broker_deferred(
        &mut self,
        run_id: &str,
        decision: super::approval::ApprovalDecision,
        principal: super::approval::ApprovalPrincipal,
    ) -> Result<super::approval::BrokerOutcome> {
        self.resolve_via_broker_inner(run_id, decision, principal, false)
    }

    fn resolve_via_broker_inner(
        &mut self,
        run_id: &str,
        decision: super::approval::ApprovalDecision,
        principal: super::approval::ApprovalPrincipal,
        drive_inline_capability_tail: bool,
    ) -> Result<super::approval::BrokerOutcome> {
        // A decision on a copy another writer has since moved on would resume
        // or overwrite a gate that is no longer the one stored.
        self.refuse_stale_gate_copy(run_id)?;
        let broker = Arc::clone(&self.approval_broker);
        if let Some(step) = self.active_runs.get(run_id).and_then(|run| {
            (run.status == SopRunStatus::PausedCheckpoint).then_some(run.current_step)
        }) {
            if let Some(outcome) =
                broker.authorize_checkpoint(self, run_id, step, &decision, &principal)?
            {
                return Ok(outcome);
            }
            if let super::approval::ApprovalDecision::Revise { guidance } = &decision {
                self.revise_checkpoint_with_principal(
                    run_id,
                    guidance,
                    decision.clone(),
                    principal,
                )?;
                return Ok(super::approval::BrokerOutcome::Resolved(
                    super::approval::ResolveOutcome::Revised,
                ));
            }
            let action = self.decide_checkpoint_with_principal(
                run_id,
                decision,
                principal,
                drive_inline_capability_tail,
            )?;
            return Ok(super::approval::BrokerOutcome::Resolved(
                super::approval::ResolveOutcome::Resumed(Box::new(action)),
            ));
        }
        broker.resolve(self, run_id, decision, principal)
    }
    /// Reconstruct in-flight runs from the store at startup (durable backends).
    /// No-op for the in-memory default. Does not overwrite already-present runs.
    pub fn restore_runs(&mut self) {
        match self.store.load_active_runs() {
            Ok(runs) => {
                let mut restored = 0usize;
                // Parking is durable before its out-of-band notice is attempted. A
                // daemon can therefore exit in the interval between those two
                // operations; replay the existing request seam after restore so a
                // parked gate cannot become invisible forever. Delivery is
                // intentionally at-least-once and keeps the canonical gate
                // reference, allowing adapters to de-duplicate it if needed.
                let mut replay_parked_requests = Vec::new();
                let mut finalize_cancel_requests = Vec::new();
                for pr in runs {
                    // A run this engine already holds is live state; the stored
                    // snapshot is at best equal to it and usually older. Keep
                    // the in-memory run so a repeated restore cannot rewind a
                    // run to an earlier step or drop its recorded step results.
                    if self.active_runs.contains_key(&pr.run.run_id) {
                        continue;
                    }
                    // A1: a run persisted while parked at a HITL approval / paused at
                    // a deterministic checkpoint normally holds NO exec claim - it
                    // released its slot on park. Restore it WITHOUT re-establishing a
                    // claim unless the live claim is explicitly marked as retained
                    // after a failed terminal checkpoint decision.
                    //
                    // An executing (Running/Pending) run DID hold a claim, so
                    // re-establish it WITHOUT admission caps: it was already admitted
                    // before the restart, so reconstruction is not new admission. This
                    // keeps `active_runs` and the live-claim count aligned 1:1 even for
                    // an over-cap restored set (the old capped `try_claim_run` silently
                    // dropped the claim over cap, leaving a locally active run with no
                    // store claim). On a renew error the run is left out of
                    // `active_runs` rather than cached orphaned, and the failure is
                    // logged loudly.
                    let parked = !holds_exec_claim(pr.run.status);
                    if parked {
                        let retained = match self
                            .store
                            .has_retained_terminal_rollback_claim(&pr.run.run_id)
                        {
                            Ok(retained) => retained,
                            Err(e) => {
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Note
                                    )
                                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                    .with_attrs(
                                        ::serde_json::json!({
                                            "run_id": pr.run.run_id.as_str(),
                                            "error": e.to_string(),
                                        })
                                    ),
                                    "SOP engine: failed to inspect parked claim retention marker; failing closed (assuming retained)"
                                );
                                // FAIL CLOSED: a transient inspection read error must NOT
                                // discard a claim the terminal-rollback marker may exist to
                                // preserve (mapping it to `false` here would route into the
                                // release branch and drop that claim). Assume retained: the
                                // run keeps its claim. `heartbeat_claim` is an UPDATE-only
                                // no-op when the claim row is in fact already gone, so this
                                // cannot resurrect a released claim; the lease reaper reclaims
                                // a genuine orphan later. Erring toward keeping is the safe
                                // direction - releasing here could strand a run a real failed
                                // terminal write left restorable.
                                true
                            }
                        };
                        if retained && Self::terminal_rollback_marker_is_stale(&pr.run) {
                            // Crash-window reconcile: a terminal-rollback retention
                            // marker is legitimate ONLY when a genuine TERMINAL write
                            // failed and left the run restorable in its PRE-terminal
                            // parked state — i.e. still awaiting the (retried) decision
                            // at its current checkpoint, with NO recorded result for that
                            // step. A marker on a run that ALREADY recorded a terminal
                            // result for its current step reached this parked gate through
                            // a COMPLETED failure-route continuation (e.g. a denied
                            // checkpoint that Retried and re-parked). Its marker is stale —
                            // release it now rather than renew it forever.
                            ::zeroclaw_log::record!(
                                INFO,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Note
                                )
                                .with_attrs(::serde_json::json!({
                                    "run_id": pr.run.run_id.as_str(),
                                    "current_step": pr.run.current_step,
                                })),
                                "SOP engine: releasing stale terminal-rollback claim on a continued parked run"
                            );
                            self.release_claim_best_effort(&Self::claim_handle_for_run(&pr.run));
                        } else if retained {
                            self.claims_retained_after_terminal_rollback
                                .insert(pr.run.run_id.clone());
                            self.heartbeat_claim_for_run(&pr.run);
                        } else {
                            // A parked run normally holds no exec slot. A durable store
                            // written by OLD behavior can carry a stale `sop_claims` row
                            // for this run; RELEASE it now so the restored parked run is
                            // genuinely claim-less and does not block admission.
                            self.release_claim_best_effort(&Self::claim_handle_for_run(&pr.run));
                        }
                    } else if pr.run.status != SopRunStatus::PauseRequested
                        && let Err(e) = self
                            .store
                            .renew_claim_for_restore(&pr.run.run_id, &pr.run.sop_name)
                    {
                        let span = ::zeroclaw_log::attribution_span!(&pr.run);
                        let _guard = span.enter();
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "run_id": pr.run.run_id.as_str(),
                                "sop_name": pr.run.sop_name.as_str(),
                                "error": e.to_string(),
                            })),
                            "SOP engine: dropping restored run, could not re-establish its store claim"
                        );
                        continue;
                    }
                    let run_id = pr.run.run_id.clone();
                    let status = pr.run.status;
                    let revision = pr.revision;
                    if self.active_runs.insert(run_id.clone(), pr.run).is_none() {
                        self.note_run_revision(&run_id, revision);
                        restored += 1;
                        match status {
                            SopRunStatus::WaitingApproval | SopRunStatus::PausedCheckpoint => {
                                replay_parked_requests.push(run_id)
                            }
                            SopRunStatus::CancelRequested => finalize_cancel_requests.push(run_id),
                            SopRunStatus::PauseRequested => {
                                self.observed_pauses.insert(run_id);
                            }
                            _ => {}
                        }
                    }
                }
                self.check_restored_pauses();
                // A restored cancellation request has no process-local work
                // left in flight, so startup itself is a safe execution
                // boundary. Finalize before any restored work can resume.
                for run_id in finalize_cancel_requests {
                    if let Err(e) = self.finish_requested_cancellation(&run_id) {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Fail
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "run_id": run_id,
                                "error": e.to_string(),
                            })),
                            "SOP engine: failed to finalize restored cancellation request"
                        );
                    }
                }
                // Reuse the same policy resolution and request construction used
                // by a newly parked run. Restored runs already released any claim,
                // so this is delivery recovery only, not another park transition.
                for run_id in replay_parked_requests {
                    self.notify_park_request(&run_id);
                }
                if restored > 0 {
                    let span = ::zeroclaw_log::info_span!(
                        target: "zeroclaw_log_internal_scope",
                        "zeroclaw_scope",
                        sop_name = "*",
                    );
                    let _guard = span.enter();
                    ::zeroclaw_log::record!(
                        INFO,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_attrs(::serde_json::json!({"restored": restored})),
                        &format!("SOP engine restored {restored} run(s) from store")
                    );
                }
            }
            Err(e) => {
                let span = ::zeroclaw_log::info_span!(
                    target: "zeroclaw_log_internal_scope",
                    "zeroclaw_scope",
                    sop_name = "*",
                );
                let _guard = span.enter();
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": e.to_string()})),
                    "SOP engine: failed to restore runs from store"
                );
            }
        }
        self.restore_finished_runs();
    }

    /// Seed the display retention window (`finished_runs`) from the store's
    /// terminal records at boot, newest-first and capped at `max_finished_runs`.
    /// Terminal runs are durable but not part of the active-run rehydrate set, so
    /// without this the Runs surface drops all completed/failed/cancelled runs
    /// across a restart even though they remain on disk.
    fn restore_finished_runs(&mut self) {
        let limit = self.config.max_finished_runs;
        match self.store.load_terminal_runs(limit) {
            Ok(runs) => {
                let mut seeded = 0usize;
                for pr in runs {
                    let span = ::zeroclaw_log::attribution_span!(&pr.run);
                    let _guard = span.enter();
                    ::zeroclaw_log::record!(
                        DEBUG,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Success)
                            .with_attrs(::serde_json::json!({
                                "run_id": pr.run.run_id.as_str(),
                                "sop_name": pr.run.sop_name.as_str(),
                            })),
                        "SOP engine: seeded terminal run into the retention window"
                    );
                    self.finished_runs.push(pr.run);
                    seeded += 1;
                }
                self.finished_runs
                    .sort_by(|a, b| a.started_at.cmp(&b.started_at));
                if seeded > 0 {
                    let span = ::zeroclaw_log::info_span!(
                        target: "zeroclaw_log_internal_scope",
                        "zeroclaw_scope",
                        sop_name = "*",
                    );
                    let _guard = span.enter();
                    ::zeroclaw_log::record!(
                        INFO,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_attrs(::serde_json::json!({"seeded": seeded})),
                        &format!(
                            "SOP engine seeded {seeded} terminal run(s) into the retention window"
                        )
                    );
                }
            }
            Err(e) => {
                let span = ::zeroclaw_log::info_span!(
                    target: "zeroclaw_log_internal_scope",
                    "zeroclaw_scope",
                    sop_name = "*",
                );
                let _guard = span.enter();
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": e.to_string()})),
                    "SOP engine: failed to seed terminal runs from store"
                );
            }
        }
    }

    /// Next revision for a run: one past the record this engine last read or
    /// wrote, so a write from a copy that another writer has since moved on is
    /// refused by the store's revision guard. A run this engine never read (a
    /// new run) falls back to one past whatever the store holds (0 if absent).
    fn next_run_revision(&self, run_id: &str) -> u64 {
        if let Some(seen) = self.run_revisions.lock().get(run_id) {
            return seen.saturating_add(1);
        }
        match self.store.load_run(run_id) {
            Ok(Some(existing)) => existing.revision.saturating_add(1),
            _ => 0,
        }
    }

    /// The record this engine writes for `run`: stamped one past the revision
    /// it last read or wrote, and carrying this engine as its writer.
    fn persisted_run(&self, run: &SopRun) -> PersistedRun {
        self.run_record(run.clone(), self.next_run_revision(&run.run_id))
    }

    fn run_record(&self, run: SopRun, revision: u64) -> PersistedRun {
        let source = run.trigger_event.source;
        let mut pr = PersistedRun::new(run, now_iso8601(), source);
        pr.revision = revision;
        pr.writer = Some(self.writer_id.clone());
        pr
    }

    fn note_run_revision(&self, run_id: &str, revision: u64) {
        self.run_revisions
            .lock()
            .insert(run_id.to_string(), revision);
    }

    fn forget_run_revision(&mut self, run_id: &str) {
        self.clear_inline_driver(run_id);
        self.run_revisions.lock().remove(run_id);
    }

    /// Whether the store holds a newer record of `run_id` than this engine's
    /// copy: another writer advanced or finished the run since this engine
    /// last read or wrote it. A store read error is returned, not treated as
    /// "current", so callers fail closed.
    fn copy_is_stale(&self, run_id: &str) -> Result<bool> {
        let Some(seen) = self.run_revisions.lock().get(run_id).copied() else {
            return Ok(false);
        };
        Ok(self
            .store
            .load_run(run_id)?
            .is_some_and(|stored| stored.revision > seen))
    }

    /// Replace a stale copy of `run_id` with the stored record and return the
    /// `StaleRunCopy` error a caller refuses with. A terminal record moves the
    /// run to `finished_runs`; an active one replaces the in-memory copy along
    /// with this engine's per-run bookkeeping for the old copy.
    ///
    /// Adopting is not itself a refusal: callers that go ahead against the
    /// adopted record (a cancel, an unchanged gate) record nothing, and callers
    /// that refuse record it through `refused`.
    fn drop_stale_copy(&mut self, run_id: &str) -> anyhow::Error {
        let seen = self.run_revisions.lock().get(run_id).copied();
        let local_step = self.active_runs.get(run_id).map(|run| run.current_step);
        let stored = match self.store.load_run(run_id) {
            Ok(Some(stored)) => stored,
            Ok(None) => {
                return anyhow::Error::msg(crate::i18n::get_required_cli_string_with_args(
                    "cli-sop-run-copy-changed",
                    &[("run_id", run_id)],
                ));
            }
            Err(e) => {
                return anyhow::Error::msg(crate::i18n::get_required_cli_string_with_args(
                    "cli-sop-run-copy-reload-failed",
                    &[("run_id", run_id), ("error", &e.to_string())],
                ));
            }
        };
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(
                ::serde_json::json!({
                    "run_id": run_id,
                    "current_step": local_step,
                    "seen_revision": seen,
                    "stored_revision": stored.revision,
                    "stored_status": stored.run.status.to_string(),
                })
            ),
            "SOP engine: this engine's copy of the run is out of date; adopting the stored record"
        );
        // A second revision is safe only when cancellation atomically
        // recorded that it superseded the intervening pause. A retry or
        // loop can revisit the same step number in two writes as well.
        let control_only = seen.is_some_and(|revision| {
            revision.checked_add(1) == Some(stored.revision)
                || (stored.run.status == SopRunStatus::CancelRequested
                    && revision.checked_add(2) == Some(stored.revision)
                    && self.store.list_events(run_id).is_ok_and(|events| {
                        events
                            .iter()
                            .rev()
                            .find(|e| e.kind == "run_cancel_requested")
                            .is_some_and(|e| {
                                e.payload["superseded_pause_revision"].as_u64()
                                    == revision.checked_add(1)
                            })
                    }))
        });
        let same_control = control_only
            && matches!(
                stored.run.status,
                SopRunStatus::CancelRequested | SopRunStatus::PauseRequested
            );
        let finished_step = if same_control {
            self.active_runs.get_mut(run_id).and_then(|local| {
                let index = stored.run.step_results.len();
                let candidate = local.step_results.get(index)?;
                (candidate.step_number == stored.run.current_step)
                    .then(|| local.step_results.swap_remove(index))
            })
        } else {
            None
        };
        let err = anyhow::Error::new(StaleRunCopy {
            run_id: run_id.to_string(),
            local_step,
            seen_revision: seen,
            stored_revision: stored.revision,
            stored_status: stored.run.status,
            stored_step: stored.run.current_step,
            finished_step,
        });
        if is_terminal_status(stored.run.status) {
            self.adopt_terminal_record(run_id, stored.run);
        } else {
            self.claims_pending_persist.remove(run_id);
            self.claims_retained_after_terminal_rollback.remove(run_id);
            self.cancellation_finalization_ready.remove(run_id);
            self.step_budget_finalization_ready.remove(run_id);
            // A control write for this attempt does not replace its driver.
            // A different attempt (including a loop revisit) must not inherit it.
            if !same_control || local_step != Some(stored.run.current_step) {
                self.clear_inline_driver(run_id);
            }
            self.note_run_revision(run_id, stored.revision);
            self.active_runs.insert(run_id.to_string(), stored.run);
        }
        err
    }

    /// Record that a transition was refused on a stale copy, and return the
    /// error to refuse with.
    fn refused(&self, stale: anyhow::Error) -> anyhow::Error {
        if let Some(copy) = stale.downcast_ref::<StaleRunCopy>() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "run_id": copy.run_id,
                        "current_step": copy.local_step,
                        "seen_revision": copy.seen_revision,
                        "stored_revision": copy.stored_revision,
                        "stored_status": copy.stored_status.to_string(),
                    })),
                "SOP engine: refused a transition from an out-of-date copy of the run"
            );
            self.record_transition_event(
                &copy.run_id,
                "run_copy_stale",
                Some(format!(
                    "a transition from an out-of-date copy of the run (step {}) was refused; \
                     the stored record is {} on step {}, and transitions that copy logged \
                     after its last successful write were not applied",
                    copy.local_step.unwrap_or_default(),
                    copy.stored_status,
                    copy.stored_step
                )),
                ::serde_json::json!({
                    "step": copy.local_step,
                    "stored_step": copy.stored_step,
                    "stored_status": copy.stored_status.to_string(),
                    "seen_revision": copy.seen_revision,
                    "stored_revision": copy.stored_revision,
                }),
            );
        }
        stale
    }

    /// Adopt the stored record after the store refused this copy's write, and
    /// return the recorded refusal.
    fn drop_and_refuse(&mut self, run_id: &str) -> anyhow::Error {
        let stale = self.drop_stale_copy(run_id);
        self.refused(stale)
    }

    /// Adopt the stored record of a held run if this engine's copy is stale,
    /// returning the `StaleRunCopy` error a caller refuses with.
    fn adopt_if_stale(&mut self, run_id: &str) -> Result<Option<anyhow::Error>> {
        if self.active_runs.contains_key(run_id) && self.copy_is_stale(run_id)? {
            return Ok(Some(self.drop_stale_copy(run_id)));
        }
        Ok(None)
    }

    /// A driver boundary's transition passed the stale check, but its write was
    /// refused because another writer moved the run on in between. A refused
    /// dispatch or park write has adopted the stored record already; a refused
    /// terminal write has not, so adopt it here. As at the stale check, a
    /// control request through another engine is consumed at this boundary
    /// so the run is not left claimed with nobody to finish it.
    /// Anything else stays refused, and an error that is not a refused write,
    /// or a reload that fails, is returned unchanged.
    fn finish_control_after_refused_write(
        &mut self,
        run_id: &str,
        advanced: Result<SopRunAction>,
    ) -> Result<SopRunAction> {
        let (mut stale, recorded) = match advanced {
            Err(e) if err_is_stale_terminal_write(&e) => {
                let stale = self.drop_stale_copy(run_id);
                if !err_is_stale_run_copy(&stale) {
                    return Err(e);
                }
                (stale, false)
            }
            // A refused dispatch or park write has recorded its refusal.
            Err(e) if err_is_stale_run_copy(&e) => (e, true),
            advanced => return advanced,
        };
        // A pause can win the store revision after the driver's stale check.
        // Route the result already produced, never execute that step again.
        if let Some(copy) = stale.downcast_mut::<StaleRunCopy>()
            && copy.stored_status == SopRunStatus::PauseRequested
            && let Some(result) = copy.finished_step.take()
        {
            return self.advance_current_step(run_id, result);
        }
        self.restore_finished_step_for_cancel(run_id, &mut stale);
        if let Some(cancelled) = self.finish_requested_cancellation(run_id)? {
            return Ok(cancelled);
        }
        Err(if recorded { stale } else { self.refused(stale) })
    }

    fn restore_finished_step_for_cancel(&mut self, run_id: &str, stale: &mut anyhow::Error) {
        if let Some(copy) = stale.downcast_mut::<StaleRunCopy>()
            && let Some(run) = self.active_runs.get_mut(run_id)
            && run.status == SopRunStatus::CancelRequested
            && run.current_step == copy.stored_step
            && let Some(step) = copy.finished_step.take()
        {
            run.step_results.push(step);
        }
    }

    /// Refuse a gate decision on a held run whose stored record is newer than
    /// this engine's copy. The stored record is adopted first, so a retry works
    /// from current state instead of being refused again. When the stored
    /// record still presents the same gate (same status, step and gate
    /// revision), only its revision moved (an escalation re-stamp, say), so the
    /// decision goes ahead against the adopted record instead of being refused.
    fn refuse_stale_gate_copy(&mut self, run_id: &str) -> Result<()> {
        if self.activation_rollback_pending(run_id) {
            bail!(crate::i18n::get_required_cli_string(
                "cli-sop-run-unavailable"
            ));
        }
        let gate = |run: &SopRun| (run.status, run.current_step, run.revision);
        let Some(before) = self.active_runs.get(run_id).map(gate) else {
            return Ok(());
        };
        match self.adopt_if_stale(run_id)? {
            Some(stale)
                if err_is_stale_run_copy(&stale)
                    && self.active_runs.get(run_id).map(gate) == Some(before) =>
            {
                Ok(())
            }
            Some(stale) => Err(self.refused(stale)),
            None => Ok(()),
        }
    }

    /// Restore `prior` after a failed transition, unless the failure was a
    /// stale copy: that path already adopted the stored record, and putting
    /// the old copy back would pair stale content with the stored revision.
    fn restore_prior_run(&mut self, run_id: &str, prior: SopRun, err: &anyhow::Error) {
        if !err_is_stale_run_copy(err) {
            self.active_runs.insert(run_id.to_string(), prior);
        }
    }

    /// Reconcile this engine's view with a terminal record another writer
    /// stored: the run leaves `active_runs` and joins `finished_runs`. This is
    /// view reconciliation, not another completion.
    fn adopt_terminal_record(&mut self, run_id: &str, run: SopRun) {
        self.claims_pending_persist.remove(run_id);
        self.claims_retained_after_terminal_rollback.remove(run_id);
        self.cancellation_finalization_ready.remove(run_id);
        self.step_budget_finalization_ready.remove(run_id);
        self.active_runs.remove(run_id);
        self.forget_run_revision(run_id);
        self.finished_runs.retain(|run| run.run_id != run_id);
        self.finished_runs.push(run);
        let max = self.config.max_finished_runs;
        if max > 0 && self.finished_runs.len() > max {
            let excess = self.finished_runs.len() - max;
            self.finished_runs.drain(..excess);
        }
    }

    /// Persist an active run that is about to hand out its next step, and
    /// refuse to hand it out if the store holds newer state than this copy.
    /// Other persist failures stay best-effort, as in `persist_active`.
    fn persist_active_before_dispatch(&mut self, run_id: &str) -> Result<()> {
        if matches!(
            self.persist_active_checked_with_capacity(run_id, None),
            ActivePersistOutcome::Stale
        ) {
            return Err(self.drop_and_refuse(run_id));
        }
        self.note_step_dispatch(run_id);
        Ok(())
    }

    /// Persist a still-active run (best-effort; logs on failure). Cheap no-op
    /// effect for the in-memory default.
    fn persist_active(&self, run_id: &str) {
        let _ = self.persist_active_checked(run_id);
    }

    /// Persist a still-active run and REPORT whether the durable write succeeded.
    /// Returns `true` if there is no such active run (nothing to persist) or the
    /// snapshot was saved; `false` only if `save_run` errored. The park paths use
    /// this so they release the exec claim ONLY after the parked snapshot is
    /// durably written: a run parked in memory but NOT persisted must keep its
    /// slot, or a crash would leave the approval/checkpoint lost while newer
    /// triggers had already admitted into the "freed" slot.
    fn persist_active_checked(&self, run_id: &str) -> bool {
        matches!(
            self.persist_active_checked_with_capacity(run_id, None),
            ActivePersistOutcome::Saved
        )
    }

    fn persist_active_checked_with_capacity(
        &self,
        run_id: &str,
        max_pending: Option<usize>,
    ) -> ActivePersistOutcome {
        let Some(run) = self.active_runs.get(run_id) else {
            return ActivePersistOutcome::Saved;
        };
        self.heartbeat_claim_for_run(run);
        // Each persist is a new state revision; the store rejects a
        // same-revision divergent write, so advance past what is stored.
        let pr = self.persisted_run(run);
        let saved = match max_pending {
            None if run.status == SopRunStatus::PausedByOperator => {
                let event = Self::operator_event(run, "run_paused_by_operator", None);
                self.store
                    .save_run_with_event(&pr, &event)
                    .map(|_| ActivePersistOutcome::Saved)
            }
            Some(max_pending) => self
                .store
                .save_run_with_pending_capacity(&pr, max_pending)
                .map(|saved| {
                    if saved {
                        ActivePersistOutcome::Saved
                    } else {
                        ActivePersistOutcome::CapacityFull
                    }
                }),
            None => self
                .store
                .save_run(&pr)
                .map(|()| ActivePersistOutcome::Saved),
        };
        let outcome = match saved {
            Ok(outcome) => outcome,
            Err(e) if e.is_stale_write() => {
                Self::log_persist_failure(run_id, e);
                return ActivePersistOutcome::Stale;
            }
            Err(e) => {
                Self::log_persist_failure(run_id, e);
                ActivePersistOutcome::Failed
            }
        };
        if matches!(outcome, ActivePersistOutcome::Saved) {
            self.note_run_revision(run_id, pr.revision);
        }
        // Do not advertise a resumable operator pause until the snapshot
        // and event commit. Maintenance publishes the eventual success.
        if !matches!(outcome, ActivePersistOutcome::CapacityFull)
            && (run.status != SopRunStatus::PausedByOperator
                || matches!(outcome, ActivePersistOutcome::Saved))
        {
            self.notify_run(run, true);
        }
        outcome
    }

    fn log_persist_failure(run_id: &str, e: crate::sop::store::StoreError) {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({"run_id": run_id, "error": e.to_string()})),
            "SOP engine: failed to persist run"
        );
    }

    fn pending_capacity_limit_for_run(&self, run_id: &str) -> Option<usize> {
        let run = self.active_runs.get(run_id)?;
        if run.status == SopRunStatus::PausedByOperator {
            return None;
        }
        let sop = self.sops.iter().find(|sop| sop.name == run.sop_name)?;
        (sop.max_pending_approvals > 0).then_some(sop.max_pending_approvals as usize)
    }

    fn pending_pool_full_reason(&self, sop: &Sop) -> Option<String> {
        if sop.max_pending_approvals == 0 {
            return None;
        }
        let pending = self.pending_count_for_sop(&sop.name);
        if pending >= sop.max_pending_approvals as usize {
            Some(format!(
                "SOP '{}' pending-approval pool full ({pending}/{})",
                sop.name, sop.max_pending_approvals
            ))
        } else {
            None
        }
    }

    fn pending_pool_capacity_raced_reason(&self, sop: &Sop) -> String {
        let pending = self.pending_count_for_sop(&sop.name);
        format!(
            "SOP '{}' pending-approval pool full ({pending}/{})",
            sop.name, sop.max_pending_approvals
        )
    }

    fn log_pending_capacity_full(run_id: &str, reason: &str) {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({"run_id": run_id, "reason": reason})),
            "SOP engine: pending-approval pool full at park transition; KEEPING the exec claim"
        );
    }
    fn persisted_active_snapshot(&self, run_id: &str) -> Result<(PersistedRun, SopRun)> {
        let run = self
            .active_runs
            .get(run_id)
            .cloned()
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
        // A control write by an observer is not evidence of driver liveness.
        if !self.observed_pauses.contains(run_id) {
            self.heartbeat_claim_for_run(&run);
        }
        let persisted = self.persisted_run(&run);
        Ok((persisted, run))
    }

    /// Persist an active run transition and append its gate event as one store
    /// outcome. Used by `resolve_gate` so the durable gate ledger cannot get ahead
    /// of the run state transition it authorizes.
    pub(crate) fn persist_active_with_gate_event(
        &self,
        run_id: &str,
        event: &SopEventRecord,
    ) -> Result<()> {
        let (persisted, run) = self.persisted_active_snapshot(run_id)?;
        let revision = persisted.revision;
        self.store.save_run_with_event(&persisted, event).map_err(|e| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(
                        ::serde_json::json!({"run_id": run_id, "error": e.to_string()})
                    ),
                "SOP engine: gate resolution persistence failed; run transition and ledger remain uncommitted"
            );
            anyhow::Error::new(e)
        })?;
        self.note_run_revision(run_id, revision);
        self.notify_run(&run, true);
        Ok(())
    }

    /// Park a run (WaitingApproval / PausedCheckpoint) and free its exec slot, but
    /// ONLY after the parked snapshot is durably persisted. If the persist fails,
    /// the claim is KEPT (fail closed): the run stays correctly counted against
    /// capacity, so it is never both claimless AND un-persisted (which a crash
    /// would turn into a lost park while newer triggers had already admitted into
    /// the "freed" slot). The slot is held until a later persist succeeds,
    /// trading a little concurrency for no lost park.
    fn persist_parked_snapshot_then_release_claim(&mut self, run_id: &str) -> ParkPersistOutcome {
        self.clear_inline_driver(run_id);
        let max_pending = self.pending_capacity_limit_for_run(run_id);
        match self.persist_active_checked_with_capacity(run_id, max_pending) {
            ActivePersistOutcome::Saved => {
                self.claims_pending_persist.remove(run_id);
                self.release_claim_on_park(run_id);
                ParkPersistOutcome::Released
            }
            ActivePersistOutcome::CapacityFull => ParkPersistOutcome::CapacityFull,
            ActivePersistOutcome::Stale => ParkPersistOutcome::Stale,
            ActivePersistOutcome::Failed => {
                // Track this run so `heartbeat_active_claims` keeps renewing its KEPT
                // claim despite the park status (see `claims_pending_persist`'s doc):
                // otherwise the claim's lease goes un-renewed and the maintenance
                // reaper reclaims it once it expires, silently undoing the fail-closed
                // keep and over-admitting a newer trigger.
                self.claims_pending_persist.insert(run_id.to_string());
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"run_id": run_id})),
                    "SOP engine: parked snapshot not persisted; KEEPING the exec claim (fail closed) so the park is not lost"
                );
                ParkPersistOutcome::PersistFailed
            }
        }
    }

    /// Retry the durable persist for every run in `claims_pending_persist`. A
    /// retry that now succeeds completes the deferred park transition (releases
    /// the claim). A retry that still fails, or that now finds the pending pool
    /// full, leaves the run tracked - but the persist helper heartbeats the claim
    /// BEFORE attempting the write, unconditionally, so even an unsaved retry still
    /// renews the kept claim's lease. This is what keeps `reap_expired_claims`
    /// from reclaiming it: called every maintenance tick, a park that never
    /// manages to persist still gets its claim renewed once per tick for as long
    /// as it stays parked.
    fn retry_pending_park_persists(&mut self) {
        let pending: Vec<String> = self.claims_pending_persist.iter().cloned().collect();
        for run_id in pending {
            let Some(status) = self.active_runs.get(&run_id).map(|run| run.status) else {
                // The run left active_runs some other way (finished/evicted);
                // nothing left to retry or release.
                self.claims_pending_persist.remove(&run_id);
                continue;
            };
            let max_pending = self.pending_capacity_limit_for_run(&run_id);
            match self.persist_active_checked_with_capacity(&run_id, max_pending) {
                ActivePersistOutcome::Saved => {
                    self.claims_pending_persist.remove(&run_id);
                    // Only release the claim if the run is STILL parked. The entry
                    // guards in `resolve_gate`/`approve_step`/`resume_deterministic_run`
                    // (`is_park_persist_pending`) already refuse to resume a run while
                    // it is tracked here, so this should be unreachable in practice -
                    // but if a run somehow left the parked state without going through
                    // one of those guarded paths, its claim is now legitimately held
                    // by that transition and must NOT be released out from under it.
                    if !holds_exec_claim(status) {
                        self.release_claim_on_park(&run_id);
                        // The initial park deliberately withheld its route notice while
                        // the snapshot was not durable. This successful retry is the
                        // single point that makes the parked gate recoverable, so emit
                        // the deferred request now. Removing the pending marker first
                        // prevents later maintenance ticks from sending it again.
                        self.notify_park_request(&run_id);
                    }
                }
                ActivePersistOutcome::CapacityFull | ActivePersistOutcome::Failed => {}
                ActivePersistOutcome::Stale => {
                    self.claims_pending_persist.remove(&run_id);
                    let mut stale = self.drop_and_refuse(&run_id);
                    if status == SopRunStatus::PausedByOperator {
                        self.restore_finished_step_for_cancel(&run_id, &mut stale);
                        if self
                            .active_runs
                            .get(&run_id)
                            .is_some_and(|run| run.status == SopRunStatus::CancelRequested)
                        {
                            self.cancellation_finalization_ready.insert(run_id);
                        }
                    }
                }
            }
        }
    }

    fn retry_capacity_blocked_gated_pends(&mut self) {
        let candidates: Vec<String> = self
            .active_runs
            .values()
            .filter(|run| run.status == SopRunStatus::Pending)
            .map(|run| run.run_id.clone())
            .collect();

        for run_id in candidates {
            let Some((sop, step)) = self.active_runs.get(&run_id).and_then(|run| {
                let sop = self.sops.iter().find(|sop| sop.name == run.sop_name)?;
                // Resolve the gated step by NUMBER, not vector index: step numbers
                // are not required to be contiguous/1-based, so an index lookup
                // strands a non-contiguous pending step (it never re-promotes and
                // leaks its exec claim).
                let step = sop
                    .steps
                    .iter()
                    .find(|step| step.number == run.current_step)?;
                pending_step_blocks_direct_advance(
                    &sop_for_run(sop, run.decided_mode),
                    step,
                    run_has_executed_step(run),
                )
                .then(|| (sop.clone(), step.clone()))
            }) else {
                continue;
            };

            if self.pending_pool_full_reason(&sop).is_some() {
                continue;
            }

            if step.kind == SopStepKind::Checkpoint {
                if let Err(e) = self.persist_deterministic_state(&run_id, &sop, true) {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "run_id": run_id,
                                "error": e.to_string(),
                            })),
                        "SOP maintenance: checkpoint pending-cap retry could not persist state"
                    );
                    continue;
                }
                if let Some(run) = self.active_runs.get_mut(&run_id) {
                    run.status = SopRunStatus::PausedCheckpoint;
                    run.waiting_since = Some(now_iso8601());
                }
            } else if let Some(run) = self.active_runs.get_mut(&run_id) {
                run.status = SopRunStatus::WaitingApproval;
                run.waiting_since = Some(now_iso8601());
            }

            match self.persist_parked_snapshot_then_release_claim(&run_id) {
                // The park is now durable: deliver the deferred approval-request
                // notice withheld while the initial persist was failing. This is a
                // no-op when the step has no policy request route.
                ParkPersistOutcome::Released => self.notify_park_request(&run_id),
                ParkPersistOutcome::PersistFailed => {}
                ParkPersistOutcome::Stale => {
                    let _ = self.drop_and_refuse(&run_id);
                }
                ParkPersistOutcome::CapacityFull => {
                    let reason = self.pending_pool_capacity_raced_reason(&sop);
                    Self::log_pending_capacity_full(&run_id, &reason);
                    self.mark_step_pending(&run_id, &sop, step.number, reason);
                }
            }
        }
    }

    /// True if `run_id`'s exec claim is being kept pending a retried park persist
    /// (`claims_pending_persist`): its most recent park snapshot has not yet been
    /// durably written. The three resume paths (`resolve_gate` via
    /// `clear_waiting_gate`, `approve_step`, `resume_deterministic_run`) must
    /// refuse to proceed while this is true - the kept claim predates the resume
    /// attempt, so a later rollback (on a ledger/audit failure) or a maintenance
    /// retry's release would either drop a claim that must survive, or release a
    /// claim out from under a run that has since started executing. Fail closed
    /// here instead: the gate/checkpoint stays parked, re-resolvable once a
    /// maintenance tick's retry durably persists the park.
    pub(crate) fn is_park_persist_pending(&self, run_id: &str) -> bool {
        self.claims_pending_persist.contains(run_id)
    }

    /// A prompt becomes stale only after a replacement presentation is durable.
    /// A gate can update its in-memory revision before its parked snapshot saves;
    /// finalizing the old prompt in that window would leave operators without a
    /// recoverable replacement after a crash.
    pub fn is_gate_reference_superseded(&self, run_id: &str, reference_revision: u32) -> bool {
        self.active_runs.get(run_id).is_some_and(|run| {
            run.revision != reference_revision && !self.is_park_persist_pending(run_id)
        })
    }

    /// Admit a run through the store CAS claim before it becomes locally active.
    /// The durable store is the concurrency source of truth; `active_runs` is the
    /// execution cache/status surface.
    fn claim_admission(&self, run_id: &str, sop: &Sop) -> Result<ClaimToken> {
        match self.store.try_claim_run(
            run_id,
            &sop.name,
            sop.max_concurrent as usize,
            self.config.max_concurrent_total,
        ) {
            Ok(Some(token)) => Ok(token),
            Ok(None) => {
                bail!(
                    "Cannot start SOP '{}': cooldown or concurrency limit reached",
                    sop.name
                );
            }
            Err(e) => Err(anyhow::Error::new(e)),
        }
    }

    fn release_claim_best_effort(&self, token: &ClaimToken) {
        if let Err(e) = self.store.release_claim(token) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "run_id": token.run_id.as_str(),
                        "error": e.to_string(),
                    })),
                "SOP engine: failed to release run admission claim"
            );
        }
    }

    fn claim_handle_for_run(run: &SopRun) -> ClaimToken {
        ClaimToken {
            run_id: run.run_id.clone(),
            sop_name: run.sop_name.clone(),
            claimed_at: String::new(),
            lease_expires: String::new(),
            holder: "engine".to_string(),
        }
    }

    fn heartbeat_claim_for_run(&self, run: &SopRun) {
        let token = Self::claim_handle_for_run(run);
        if let Err(e) = self.store.heartbeat_claim(&token) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "run_id": run.run_id.as_str(),
                        "error": e.to_string(),
                    })),
                "SOP engine: failed to heartbeat run admission claim"
            );
        }
    }

    fn check_restored_pauses(&mut self) {
        // A turn may disappear after accepting a pause, or before seeing
        // another engine's request. Check the durable revision before renewal.
        for (id, driver) in &self.local_drivers {
            if !driver.is_live() {
                self.observed_pauses.insert(id.clone());
            }
        }
        for id in std::mem::take(&mut self.observed_pauses) {
            if let Err(error) = self.check_restored_pause(&id) {
                if !self.has_pending_orphan_settlement(&id) {
                    self.observed_pauses.insert(id.clone());
                }
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_attrs(serde_json::json!({"run_id": id, "error": error.to_string()})),
                    "SOP engine: could not check restored pause lease"
                );
            }
        }
    }

    fn check_restored_pause(&mut self, id: &str) -> Result<()> {
        let _ = self.adopt_if_stale(id)?;
        let Some(run) = self.active_runs.get(id) else {
            return Ok(());
        };
        if !matches!(
            run.status,
            SopRunStatus::PauseRequested | SopRunStatus::CancelRequested
        ) {
            return Ok(());
        }
        // From now on the observer or the fenced settlement retry owns
        // recovery. Do not register the dead turn again on a failed write.
        if self.local_drivers.get(id).is_some_and(LocalDriver::is_live) {
            return Ok(());
        }
        self.local_drivers.remove(id);
        let revision = self
            .run_revisions
            .lock()
            .get(id)
            .copied()
            .ok_or_else(|| anyhow::Error::msg("missing restored revision"))?;
        if !self
            .store
            .try_claim_abandoned_pause(id, &run.sop_name, revision)?
        {
            self.observed_pauses.insert(id.to_owned());
        } else {
            // Only an expired or missing lease at this exact revision permits
            // recovery. The ordinary orphan queue owns terminal-write retries.
            self.settle_orphaned_run(id, OrphanedRunSettlement::AbandonedPause { revision })?;
        }
        Ok(())
    }

    fn heartbeat_active_claims(&self) {
        // Only EXECUTING runs hold a claim; a parked run released its claim on park,
        // so heartbeating it would (on a durable store carrying a stale row from the
        // old behavior) extend a claim that should be gone. Skip parked runs. A run
        // in `claims_pending_persist` (a park whose snapshot failed to persist,
        // KEEPING its claim) is renewed by `retry_pending_park_persists` instead -
        // called just before this each tick - so its kept claim's lease never goes
        // un-renewed even while parked.
        for run in self.active_runs.values() {
            if holds_exec_claim(run.status) && !self.observed_pauses.contains(&run.run_id) {
                self.heartbeat_claim_for_run(run);
            }
        }
        for run_id in &self.claims_retained_after_terminal_rollback {
            if let Some(run) = self.active_runs.get(run_id)
                && !holds_exec_claim(run.status)
            {
                self.heartbeat_claim_for_run(run);
            }
        }
    }

    /// A1: release a parked run's exec claim so its concurrency slot frees for
    /// other triggers. A run waiting on a human approval (or paused at a
    /// deterministic checkpoint) is not executing, so it must not hold an
    /// execution slot. The run stays in `active_runs` - every reader (gate_state,
    /// overdue_waiting_run_ids, resolve_gate, resume) and `finish_run` rely on it
    /// still being there; only the store CAS claim is dropped. Best-effort +
    /// logged. Persist the parked state BEFORE calling this so a crash in the
    /// window leaves a restorable parked run rather than a freed-but-unpersisted one.
    pub(crate) fn release_claim_on_park(&self, run_id: &str) {
        if let Some(run) = self.active_runs.get(run_id) {
            self.release_claim_best_effort(&Self::claim_handle_for_run(run));
        }
    }

    /// Checked counterpart to `release_claim_on_park`: release a parked run's exec
    /// claim and REPORT a store failure instead of swallowing it. Used on the
    /// checkpoint-denial CONTINUATION path, where the reacquired claim still carries
    /// the durable terminal-rollback retention marker. If that release is swallowed
    /// and fails, the marker survives on a run that actually CONTINUED (did not
    /// terminal-rollback), and `restore_runs` would then renew that stale claim
    /// forever, leaking the slot. Returning the error lets the caller fail closed
    /// (roll back + surface it) rather than report success with a live marker.
    /// `Ok(())` when there is no such active run (nothing to release).
    fn release_claim_checked(&self, run_id: &str) -> Result<(), crate::sop::store::StoreError> {
        match self.active_runs.get(run_id) {
            Some(run) => self.store.release_claim(&Self::claim_handle_for_run(run)),
            None => Ok(()),
        }
    }

    /// Whether a durable terminal-rollback retention marker on a restored parked
    /// run is STALE. A legitimate marker guards a run whose TERMINAL write failed and
    /// left it restorable in its pre-terminal parked state — still awaiting the
    /// retried decision at its current checkpoint, which therefore has NO recorded
    /// result yet. If the current step ALREADY has a recorded `step_result`, the run
    /// reached this parked gate through a COMPLETED failure-route continuation (e.g. a
    /// denied checkpoint that `Retry`-re-parked at the same step), so the marker is
    /// stale and must be released rather than renewed forever.
    ///
    /// This is a HEURISTIC, not an exact classifier, and it errs on the SAFE side.
    /// It has two disclosed residuals, both bounded and benign:
    /// - It does NOT catch a denial that routed via `Goto` to a DIFFERENT, fresh
    ///   checkpoint (new current step, no result yet): that durable footprint is
    ///   indistinguishable from a legitimate terminal rollback at that fresh checkpoint,
    ///   so a stale marker there survives. The checked continuation release plus the
    ///   lease reaper cover that path in the non-crash case (see `deny_checkpoint`).
    /// - Symmetrically, it CAN flag a legitimate marker: a `Retry` checkpoint denied
    ///   enough times to re-park at the same step (leaving a `Failed` result there) and
    ///   then routed to a terminal `Fail` whose terminal write fails takes
    ///   `deny_checkpoint`'s retain-and-restore branch while carrying a result for its
    ///   current step; a restart before re-resolution would release that legitimate
    ///   marker. That direction is safe: the run is still restored into `active_runs`
    ///   (never lost) and only loses its HELD slot, degrading to standard parked
    ///   semantics — it re-acquires its exec slot on its next decision, capped
    ///   (subject to `max_concurrent`/`max_concurrent_total`) via
    ///   `reacquire_claim_on_resume` for an approval or checkpoint-approve resume, or
    ///   uncapped via `reacquire_claim_uncapped` for a subsequent denial. No double
    ///   execution, no permanent leak, no hard-cap violation.
    fn terminal_rollback_marker_is_stale(run: &SopRun) -> bool {
        run.step_results
            .iter()
            .any(|result| result.step_number == run.current_step)
    }

    /// A1: re-establish a RESUMING run's exec claim, subject to the SOP's per-SOP
    /// `max_concurrent` AND the global `max_concurrent_total`. A run parked at a HITL
    /// approval / deterministic checkpoint released its exec slot on park; resuming
    /// it must re-admit through the SAME store CAS (`try_claim_run`) a fresh start
    /// uses, so a burst of simultaneous approvals can never push executing runs past
    /// the configured caps. (That burst is the reviewed defect: many runs park,
    /// releasing their slots, then all resume at once - the uncapped restore path
    /// let them oversubscribe.) Three outcomes:
    /// - `Ok(())`                 a slot was available; the run holds its claim and may resume.
    /// - `Err(ResumeAtCapacity)`  the cap is saturated. TYPED backpressure, NOT a fault:
    ///   the caller leaves the run parked and re-resolvable (`resolve_gate` reports
    ///   `DeferredAtCapacity`; the checkpoint paths surface it to the operator), and a
    ///   later approval attempt or the timeout tick's retry resumes it once a slot frees.
    /// - `Err(_)`                 a store fault (fail-closed, as before): abort the resume,
    ///   never execute uncounted.
    ///
    /// A missing run is a no-op `Ok` (the caller already validated it exists). The
    /// checkpoint-DENIAL path uses `reacquire_claim_uncapped` instead - a denial may
    /// TERMINATE the run, and gating a terminating run on a free slot would refuse to
    /// end it under load and strand it.
    pub(crate) fn reacquire_claim_on_resume(&self, run_id: &str) -> Result<()> {
        let Some((rid, sop_name)) = self
            .active_runs
            .get(run_id)
            .map(|run| (run.run_id.clone(), run.sop_name.clone()))
        else {
            return Ok(());
        };
        // Resolve the per-SOP cap exactly as the normal admit path does. The resume
        // pre-flights (`can_clear_waiting_gate` / `can_advance_deterministic_step`)
        // already proved the SOP is still loaded before we reach here; if it somehow
        // is not, fail closed rather than resume uncounted.
        let per_sop_cap = self
            .get_sop(&sop_name)
            .map(|sop| sop.max_concurrent as usize);
        let Some(per_sop_cap) = per_sop_cap else {
            return Err(anyhow::Error::msg(format!(
                "failed to re-acquire exec claim on resume for run {rid}: SOP '{sop_name}' no longer loaded"
            )));
        };
        match self.store.try_claim_run(
            &rid,
            &sop_name,
            per_sop_cap,
            self.config.max_concurrent_total,
        ) {
            Ok(Some(_token)) => Ok(()),
            Ok(None) => Err(anyhow::Error::new(ResumeAtCapacity {
                run_id: rid,
                sop_name,
            })),
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "run_id": rid.as_str(),
                            "error": e.to_string(),
                        })),
                    "SOP engine: resume aborted, could not re-acquire the run admission claim (fail-closed)"
                );
                Err(anyhow::Error::msg(format!(
                    "failed to re-acquire exec claim on resume for run {rid}: {e}"
                )))
            }
        }
    }

    /// UNCAPPED exec-claim re-establishment, for the checkpoint-DENIAL path only
    /// (`deny_checkpoint`). A denial may TERMINATE the run - it reacquires the claim
    /// to write terminal state and the terminal-rollback retention marker atomically,
    /// so this is rollback/atomicity machinery, not new admission, and must never be
    /// blocked by the concurrency cap (refusing to terminate a run under load would
    /// strand it, since it already released its slot at park). This is the ORIGINAL
    /// uncapped restore behavior; the capped `reacquire_claim_on_resume` above governs
    /// the three resume-to-continue paths (approval approve, checkpoint approve,
    /// deterministic resume). Fail-CLOSED on a store error, as before.
    pub(crate) fn reacquire_claim_uncapped(&self, run_id: &str) -> Result<()> {
        let Some(run) = self.active_runs.get(run_id) else {
            return Ok(());
        };
        self.store
            .renew_claim_for_restore(&run.run_id, &run.sop_name)
            .map(|_| ())
            .map_err(|e| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "run_id": run.run_id.as_str(),
                            "error": e.to_string(),
                        })),
                    "SOP engine: resume aborted, could not re-acquire the run admission claim (fail-closed)"
                );
                anyhow::Error::msg(format!(
                    "failed to re-acquire exec claim on resume for run {run_id}: {e}"
                ))
            })
    }

    /// Persist a run that has reached a terminal state and release its claim atomically.
    fn persist_terminal(&mut self, run: &SopRun) -> Result<()> {
        // The terminal write is the run's final revision; advance past the last
        // active snapshot so the store's revision guard accepts it.
        self.persist_terminal_record(&self.persisted_run(run))
    }

    fn persist_terminal_record(&mut self, pr: &PersistedRun) -> Result<()> {
        let run = &pr.run;
        self.store.finish_run(&run.run_id, pr).map_err(|e| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(
                        ::serde_json::json!({"run_id": run.run_id, "error": e.to_string()})
                    ),
                "SOP engine: terminal persistence failed; run and admission claim remain active"
            );
            anyhow::Error::new(TerminalPersistenceRetained {
                run_id: run.run_id.clone(),
                source: e,
            })
        })?;
        self.forget_run_revision(&run.run_id);
        self.notify_run(run, false);
        Ok(())
    }

    /// Terminal counterpart to `persist_active_with_gate_event`: persist the
    /// terminal run, release its claim, and append the gate-resolution ledger row
    /// in one store transaction.
    fn persist_terminal_with_gate_event(
        &mut self,
        run: &SopRun,
        event: &SopEventRecord,
    ) -> Result<()> {
        let pr = self.persisted_run(run);
        self.store
            .finish_run_with_event(&run.run_id, &pr, event)
            .map_err(|e| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(
                            ::serde_json::json!({"run_id": run.run_id, "error": e.to_string()})
                        ),
                    "SOP engine: terminal gate resolution persistence failed; run and ledger remain uncommitted"
                );
                anyhow::Error::new(TerminalPersistenceRetained {
                    run_id: run.run_id.clone(),
                    source: e,
                })
            })?;
        self.forget_run_revision(&run.run_id);
        self.notify_run(run, false);
        Ok(())
    }

    fn record_transition_event(
        &self,
        run_id: &str,
        kind: &str,
        reason: Option<String>,
        payload: serde_json::Value,
    ) {
        let ev = SopEventRecord {
            run_id: run_id.to_string(),
            seq: 0,
            ts: now_iso8601(),
            kind: kind.to_string(),
            actor: None,
            reason,
            payload,
        };
        if let Err(e) = self.store.append_event(&ev) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(
                        ::serde_json::json!({"run_id": run_id, "kind": kind, "error": e.to_string()})
                    ),
                "SOP engine: failed to append transition event"
            );
        }
    }

    /// Load/reload SOPs from the configured directory, resolved against
    /// `install_root` (the install root, `config_path`'s parent).
    pub fn reload(&mut self, install_root: &Path) {
        self.sops = load_sops(
            install_root,
            self.config.sops_dir.as_deref(),
            super::parse_execution_mode(&self.config.default_execution_mode),
        );
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            &format!("SOP engine loaded {} SOPs", self.sops.len())
        );
    }

    /// Return all loaded SOP definitions.
    pub fn sops(&self) -> &[Sop] {
        &self.sops
    }

    #[cfg(test)]
    pub(crate) fn replace_sops_for_test(&mut self, sops: Vec<Sop>) {
        self.sops = sops;
    }

    /// Return all active (in-flight) runs.
    pub fn active_runs(&self) -> &HashMap<String, SopRun> {
        &self.active_runs
    }

    /// Look up a run by ID (active or finished).
    pub fn get_run(&self, run_id: &str) -> Option<&SopRun> {
        self.active_runs
            .get(run_id)
            .or_else(|| self.finished_runs.iter().find(|r| r.run_id == run_id))
    }

    /// Look up an SOP by name.
    pub fn get_sop(&self, name: &str) -> Option<&Sop> {
        self.sops.iter().find(|s| s.name == name)
    }

    // ── Trigger matching ────────────────────────────────────────

    /// Match an incoming event against all loaded SOPs and return the names of
    /// SOPs whose triggers match.
    pub fn match_trigger(&self, event: &SopEvent) -> Vec<&Sop> {
        self.sops
            .iter()
            .filter(|sop| sop.triggers.iter().any(|t| trigger_matches(t, event)))
            .collect()
    }

    /// True when any loaded SOP has a trigger of this source. Fan-in
    /// callers use this as a cheap pre-filter before building and
    /// dispatching an event.
    pub fn wants_source(&self, source: SopTriggerSource) -> bool {
        self.sops
            .iter()
            .any(|sop| sop.triggers.iter().any(|t| t.source() == source))
    }

    // ── Run lifecycle ───────────────────────────────────────────

    /// Check whether a new run can be started for the given SOP
    /// (respects cooldown and concurrency limits).
    pub fn can_start(&self, sop_name: &str) -> bool {
        let sop = match self.get_sop(sop_name) {
            Some(s) => s,
            None => return false,
        };
        let (active_for_sop, active_total) = self.exec_counts(sop_name);
        if active_for_sop >= sop.max_concurrent as usize
            || active_total >= self.config.max_concurrent_total
        {
            return false;
        }
        !self.in_cooldown(sop)
    }

    /// Live *executing* run counts `(for_sop, total)`. The store's CAS claims are
    /// the authoritative concurrency source (shared across engine holders); parked
    /// runs release their claim, so they are excluded. Falls back to the
    /// in-memory view (also parked-excluded) only if the store call errors.
    pub(crate) fn exec_counts(&self, sop_name: &str) -> (usize, usize) {
        match self.store.claim_counts(sop_name) {
            Ok(counts) => counts,
            Err(_) => (
                self.active_runs
                    .values()
                    .filter(|r| holds_exec_claim(r.status) && r.sop_name == sop_name)
                    .count(),
                self.active_runs
                    .values()
                    .filter(|r| holds_exec_claim(r.status))
                    .count(),
            ),
        }
    }

    /// Whether the SOP's cooldown window is still active (blocks a new start). Read
    /// from the shared store so every engine holder observes the same completion
    /// marker; falls back to the local finished list only on a store error.
    fn in_cooldown(&self, sop: &Sop) -> bool {
        if sop.cooldown_secs == 0 {
            return false;
        }
        let last_completed = match self.store.last_terminal_completed_at(&sop.name) {
            Ok(completed) => completed,
            Err(_) => self
                .last_finished_run(&sop.name)
                .and_then(|last| last.completed_at.clone()),
        };
        matches!(last_completed, Some(ts) if !cooldown_elapsed(&ts, sop.cooldown_secs))
    }

    /// Count runs of `sop_name` currently parked at a HITL approval / checkpoint
    /// (they hold no exec slot). This is the "pending-approval pool" A2 bounds.
    fn pending_count_for_sop(&self, sop_name: &str) -> usize {
        // Read the shared store's active-run surface so multiple engine holders see
        // one source of truth for the pending-approval pool (mirrors exec_counts,
        // which reads store claim_counts). A persisted `WaitingApproval` run parked
        // by a sibling engine is counted here, so `max_pending_approvals` is not
        // silently exceeded across processes. Fall back to this engine's local view
        // only when the store errors.
        match self.store.load_active_runs() {
            Ok(runs) => runs
                .iter()
                .filter(|pr| pr.run.sop_name == sop_name && is_authored_park(pr.run.status))
                .count(),
            Err(_) => self
                .active_runs
                .values()
                .filter(|r| r.sop_name == sop_name && is_authored_park(r.status))
                .count(),
        }
    }

    /// First active (executing or parked) run id for `sop_name`, if any - the
    /// `Coalesce` policy names the in-flight run a new trigger folds into. Resolved
    /// from the SHARED store's active-run surface (like exec/pending counts), so an
    /// engine whose local map is empty still finds a sibling engine's in-flight run
    /// and returns `Coalesce` rather than `Defer` (which on a durable transport would
    /// churn redeliveries instead of acknowledging the trigger as absorbed). Falls
    /// back to the local map only on a store error.
    fn first_active_run_for_sop(&self, sop_name: &str) -> Option<String> {
        match self.store.load_active_runs() {
            Ok(runs) => runs
                .into_iter()
                .find(|pr| pr.run.sop_name == sop_name)
                .map(|pr| pr.run.run_id),
            Err(_) => self
                .active_runs
                .values()
                .find(|r| r.sop_name == sop_name)
                .map(|r| r.run_id.clone()),
        }
    }

    /// A2: decide how to admit a matched trigger for `sop_name` under its
    /// `SopAdmissionPolicy`. `Admit` still passes through the authoritative CAS in
    /// `start_run`; the other outcomes are surfaced by the dispatch layer so a
    /// non-admitted trigger is never silently lost. A cooldown or unknown SOP drops
    /// regardless of policy (a cooldown is a deliberate rate limit, not backpressure).
    ///
    /// AUTHORITY: within a SINGLE daemon this decision is authoritative - the engine
    /// `Mutex` serializes `evaluate_admission` + the CAS claim, so two triggers cannot
    /// both admit past the policy. The exec-slot cap is additionally CAS-authoritative
    /// via the shared store even ACROSS engines. The pending-approval pool
    /// (`max_pending_approvals`), however, is only ADVISORY across engines: a run
    /// parks at approval only AFTER it has executed, so its pending slot cannot be
    /// atomically pre-reserved at admission time, and two engines sharing a store can
    /// each admit a run that later parks. Making the pending cap cross-engine-
    /// authoritative requires a store-level two-phase reservation (a follow-up); the
    /// single-daemon deployment - the common case - is fully authoritative today.
    pub fn evaluate_admission(&self, sop_name: &str) -> SopAdmission {
        let sop = match self.get_sop(sop_name) {
            Some(s) => s,
            None => {
                return SopAdmission::Drop {
                    reason: format!("SOP '{sop_name}' not loaded"),
                };
            }
        };
        if self.in_cooldown(sop) {
            return SopAdmission::Drop {
                reason: format!("SOP '{sop_name}' in cooldown"),
            };
        }

        // A redelivery must not coalesce into a withdrawn sibling or start
        // a replacement until maintenance commits its cancellation.
        if self.pending_orphan_settlements.pending.lock().values().any(|pending| {
            matches!(pending, PendingSettlement::ActivationRollback(row) if row.run.sop_name == sop_name)
        }) {
            return SopAdmission::Defer {
                reason: format!("SOP '{sop_name}' awaiting AMQP activation rollback"),
            };
        }
        let (exec_for_sop, exec_total) = self.exec_counts(sop_name);
        let pending_for_sop = self.pending_count_for_sop(sop_name);
        let exec_slot_free = exec_for_sop < sop.max_concurrent as usize
            && exec_total < self.config.max_concurrent_total;
        let policy = sop.admission_policy;

        // Pending-approval-pool backpressure (every policy but Drop, which drops).
        if sop.max_pending_approvals > 0 && pending_for_sop >= sop.max_pending_approvals as usize {
            let reason = format!("SOP '{sop_name}' pending-approval pool full ({pending_for_sop})");
            return match policy {
                SopAdmissionPolicy::Drop => SopAdmission::Drop { reason },
                _ => SopAdmission::Defer { reason },
            };
        }

        match policy {
            SopAdmissionPolicy::Parallel => {
                if exec_slot_free {
                    SopAdmission::Admit
                } else {
                    SopAdmission::Defer {
                        reason: format!("SOP '{sop_name}' execution slots full"),
                    }
                }
            }
            SopAdmissionPolicy::Hold => {
                if exec_for_sop + pending_for_sop == 0 && exec_slot_free {
                    SopAdmission::Admit
                } else {
                    SopAdmission::Defer {
                        reason: format!("SOP '{sop_name}' held (a run is already in flight)"),
                    }
                }
            }
            SopAdmissionPolicy::Coalesce => {
                if exec_for_sop + pending_for_sop == 0 && exec_slot_free {
                    SopAdmission::Admit
                } else if let Some(existing_run_id) = self.first_active_run_for_sop(sop_name) {
                    SopAdmission::Coalesce { existing_run_id }
                } else {
                    SopAdmission::Defer {
                        reason: format!("SOP '{sop_name}' execution slots full"),
                    }
                }
            }
            SopAdmissionPolicy::Drop => {
                if exec_slot_free {
                    SopAdmission::Admit
                } else {
                    SopAdmission::Drop {
                        reason: format!("SOP '{sop_name}' execution slots full (drop policy)"),
                    }
                }
            }
        }
    }

    /// A2 per-message idempotency: the run already started for `(sop_name, dedup_key)`, if
    /// one is in the bounded window AND the key is not ambiguous. Used by dispatch to
    /// coalesce a broker redelivery of the same message. Returns `None` for an AMBIGUOUS
    /// key (empty run - one a distinct fresh delivery reused): such a key must never
    /// coalesce, so its deliveries dispatch (a duplicate at worst, never a lost trigger).
    pub(crate) fn dispatch_dedup_lookup(&self, sop_name: &str, dedup_key: &str) -> Option<String> {
        let composite = dispatch_dedup_composite(sop_name, dedup_key);
        self.dispatch_dedup
            .iter()
            .find(|(k, _)| *k == composite)
            .and_then(|(_, run_id)| (!run_id.is_empty()).then(|| run_id.clone()))
    }

    /// A2: a FRESH (non-redelivery) delivery arrived for `(sop_name, dedup_key)`. If that
    /// key is ALREADY in the window a distinct delivery is REUSING a message-id (an AMQP
    /// contract violation); mark it AMBIGUOUS (empty run) so neither it nor a later
    /// redelivery ever coalesces - the safe direction is a duplicate run, never ACKing a
    /// distinct trigger away. Called BEFORE admission, so it also covers a reused-id
    /// delivery that then defers and is broker-redelivered.
    pub(crate) fn note_fresh_dispatch_key(&mut self, sop_name: &str, dedup_key: &str) {
        let composite = dispatch_dedup_composite(sop_name, dedup_key);
        if let Some(entry) = self
            .dispatch_dedup
            .iter_mut()
            .find(|(k, _)| *k == composite)
        {
            entry.1.clear();
        }
    }

    /// Record that a run started for `(sop_name, dedup_key)` so a later redelivery of the
    /// same message coalesces. A new key records its run; an existing key that maps to a
    /// DIFFERENT run (a reused message-id) is marked AMBIGUOUS (empty run - never
    /// coalesce). Bounded FIFO so the window self-trims.
    ///
    /// BEST-EFFORT and BOUNDED, by design: the window is in-memory and capped at
    /// `DISPATCH_DEDUP_CAP`. If a redelivery arrives after the process restarted or after
    /// more than the cap of other starts have pushed this key out, the dedup MISSES and
    /// the SOP may run again - this is the SAFE failure direction (an at-least-once
    /// duplicate, never a lost message). An eviction that drops a key whose run is still
    /// active is logged so the miss is observable rather than silent.
    pub(crate) fn record_dispatch_dedup(&mut self, sop_name: &str, dedup_key: &str, run_id: &str) {
        let composite = dispatch_dedup_composite(sop_name, dedup_key);
        if let Some(entry) = self
            .dispatch_dedup
            .iter_mut()
            .find(|(k, _)| *k == composite)
        {
            // Reused message-id (different run, or already ambiguous): mark ambiguous.
            if entry.1 != run_id {
                entry.1.clear();
            }
            return;
        }
        self.dispatch_dedup
            .push_back((composite, run_id.to_string()));
        while self.dispatch_dedup.len() > DISPATCH_DEDUP_CAP {
            if let Some((_, evicted_run)) = self.dispatch_dedup.pop_front()
                && self.active_runs.contains_key(&evicted_run)
            {
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(::serde_json::json!({
                            "evicted_run_id": evicted_run,
                            "cap": DISPATCH_DEDUP_CAP,
                        })),
                    "SOP dispatch: per-message dedup window evicted a still-active run's \
                     key (window full); a later redelivery of that message may re-run it"
                );
            }
        }
    }

    /// Return the active run already admitted for a semantic producer key.
    /// Terminal runs deliberately do not match: a reconciliation sweep may
    /// retry a failed review later, while simultaneous Git-channel and sweep
    /// submissions still converge on one live run.
    pub(crate) fn active_dispatch_dedup_lookup(
        &self,
        sop_name: &str,
        dedup_key: &str,
    ) -> Option<String> {
        let composite = dispatch_dedup_composite(sop_name, dedup_key);
        self.active_dispatch_dedup
            .iter()
            .rev()
            .find(|(key, _)| *key == composite)
            .and_then(|(_, run_id)| {
                self.active_runs
                    .contains_key(run_id)
                    .then(|| run_id.clone())
            })
    }

    /// Remember a semantic producer key for the run that just started.
    pub(crate) fn record_active_dispatch_dedup(
        &mut self,
        sop_name: &str,
        dedup_key: &str,
        run_id: &str,
    ) {
        let composite = dispatch_dedup_composite(sop_name, dedup_key);
        self.active_dispatch_dedup
            .retain(|(key, _)| *key != composite);
        self.active_dispatch_dedup
            .push_back((composite, run_id.to_string()));
        while self.active_dispatch_dedup.len() > DISPATCH_DEDUP_CAP {
            self.active_dispatch_dedup.pop_front();
        }
    }

    /// Drop any active producer key pointing at this run.
    ///
    /// The active-key lookup coalesces a later producer onto whatever run the
    /// key names for as long as that run stays in `active_runs`. A caller that
    /// starts a run it will not drive therefore has to withdraw the key, or the
    /// next producer is handed a run nothing is advancing instead of doing the
    /// work itself — the key would suppress real work rather than duplicate it.
    ///
    /// Only the key is withdrawn. The run is untouched, because a caller that
    /// cannot drive it is also not the right place to decide its fate.
    pub fn forget_active_dispatch_dedup_for_run(&mut self, run_id: &str) {
        self.active_dispatch_dedup
            .retain(|(_, existing)| existing != run_id);
    }

    /// Start a new SOP run. Returns the first action to take.
    /// Deterministic SOPs are automatically routed to `start_deterministic_run`.
    /// Enforce the SOP's admission policy at a start entrypoint. `Admit` proceeds;
    /// any other outcome declines the start with a descriptive error so a trigger is
    /// never run past its policy. dispatch pre-consults `evaluate_admission` and only
    /// reaches a start path on `Admit`, so re-checking here (under the same held lock)
    /// is idempotent; a DIRECT caller (`sop_execute`, or `start_deterministic_run`)
    /// would otherwise bypass Hold / Coalesce / the `max_pending_approvals` pool.
    fn enforce_admission(&self, sop_name: &str) -> Result<()> {
        match self.evaluate_admission(sop_name) {
            SopAdmission::Admit => Ok(()),
            SopAdmission::Coalesce { existing_run_id } => bail!(
                "SOP '{sop_name}' not started: coalesced into in-flight run {existing_run_id}"
            ),
            SopAdmission::Defer { reason } | SopAdmission::Drop { reason } => {
                bail!("SOP '{sop_name}' not started: {reason}")
            }
        }
    }

    fn rollback_failed_start(
        &mut self,
        run_id: &str,
        claim: &ClaimToken,
        err: anyhow::Error,
    ) -> anyhow::Error {
        if err.is::<TerminalPersistenceRetained>() {
            return err;
        }
        self.active_runs.remove(run_id);
        self.forget_run_revision(run_id);
        self.release_claim_best_effort(claim);
        err
    }

    /// Activation can persist both executing and parked siblings before
    /// any driver runs. Withdraw the action locally and supersede its snapshot
    /// with a cancellation in the same transaction that releases the claim.
    pub(crate) fn rollback_activated_run(&mut self, run_id: &str) -> Result<()> {
        let Some(mut run) = self.active_runs.remove(run_id) else {
            return Ok(());
        };
        self.claims_pending_persist.remove(run_id);
        run.status = SopRunStatus::Cancelled;
        run.completed_at = Some(now_iso8601());
        // A failed first snapshot gives us no revision to supersede. In that
        // case write only to an empty slot, never past an unseen writer.
        let revision = self
            .run_revisions
            .lock()
            .remove(run_id)
            .map_or(0, |seen| seen.saturating_add(1));
        let terminal = self.run_record(run, revision);
        self.settle_pending_run(
            run_id,
            Some(PendingSettlement::ActivationRollback(Arc::new(terminal))),
        )?;
        Ok(())
    }

    fn settle_activation_rollback(
        &mut self,
        terminal: &PersistedRun,
    ) -> Result<Option<SopRunStatus>> {
        let run_id = terminal.run_id();
        match self.persist_terminal_record(terminal) {
            Ok(()) => {
                self.remove_deterministic_state_file(&terminal.run);
                // A replacement generation may have restored the active row
                // before it inherited this retry.
                if self.active_runs.contains_key(run_id) {
                    self.adopt_terminal_record(run_id, terminal.run.clone());
                }
                Ok(Some(SopRunStatus::Cancelled))
            }
            // The store refused our revision. Leave the winning row and its
            // claim alone, including on later maintenance ticks.
            Err(e) if err_is_stale_terminal_write(&e) => Ok(None),
            Err(e) => {
                self.heartbeat_claim_for_run(&terminal.run);
                Err(e)
            }
        }
    }

    pub fn start_run(&mut self, sop_name: &str, event: SopEvent) -> Result<SopRunAction> {
        self.start_run_owned(sop_name, event, None)
    }

    /// [`Self::start_run`] for a run started INSIDE an agent turn, recording that
    /// agent on the run.
    ///
    /// An unowned procedure borrows its owner from the calling turn, which is
    /// enough right up until the run parks at an approval: the approved step
    /// resumes on the headless driver, with no turn to borrow from. Recording
    /// the initiator here is what lets that resume still run as the agent that
    /// started it. `None` for every headless trigger, which has no initiating
    /// turn to record.
    pub fn start_run_owned(
        &mut self,
        sop_name: &str,
        event: SopEvent,
        initiator: Option<&str>,
    ) -> Result<SopRunAction> {
        self.start_run_for(sop_name, event, initiator, None)
    }

    /// [`Self::start_run_owned`] for a run started in a session pinned to its
    /// owner: `memory_owner` is recorded on the run, so wherever it is driven
    /// (including resumed on the headless driver after an approval) its audit
    /// rows and its steps' memory stay on that owner's plane.
    pub fn start_run_for(
        &mut self,
        sop_name: &str,
        event: SopEvent,
        initiator: Option<&str>,
        memory_owner: Option<zeroclaw_api::memory_traits::PrincipalScope>,
    ) -> Result<SopRunAction> {
        // A start is a two-phase operation: reserve the exec slot through the
        // authoritative store CAS (no side effect yet), then activate the reserved
        // slot into a live run and dispatch its first step. The phases are split so the
        // AMQP multi-match path can reserve the WHOLE matched batch before activating
        // any of it (see `dispatch`). A single start runs both phases back-to-back.
        let reservation = self.reserve_run_slot(sop_name)?;
        self.activate_reserved_run(reservation, event, initiator, memory_owner)
    }

    /// Scope a synchronous RPC effect to a view of the canonical store that
    /// cannot wait behind a connection/writer lock while authority is held.
    /// Restore the ordinary store on success and on every returned error.
    pub(crate) fn with_nonblocking_store<T>(
        &mut self,
        effect: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let view = self.store.nonblocking()?;
        let ordinary = std::mem::replace(&mut self.store, view);
        let result = effect(self);
        self.store = ordinary;
        result
    }

    /// Start a headless-triggered run with a dispatch-decided execution mode.
    /// Dispatch has no initiating agent turn, so the initiator is `None`, as it
    /// is for every headless trigger in [`Self::start_run`].
    pub fn start_run_with_mode(
        &mut self,
        sop_name: &str,
        event: SopEvent,
        decided_mode: Option<SopExecutionMode>,
        decisions: std::collections::BTreeMap<u32, f64>,
    ) -> Result<SopRunAction> {
        let mut reservation = self.reserve_run_slot(sop_name)?;
        reservation.set_decisions(decisions);
        reservation.set_decided_mode(decided_mode);
        self.activate_reserved_run(reservation, event, None, None)
    }

    /// Phase 1 of a start: reserve `sop_name`'s exec slot through the authoritative
    /// store CAS WITHOUT creating an active run or dispatching any step — so no SOP
    /// side effect occurs yet. The returned `StartReservation` holds a live claim; the
    /// caller MUST either `activate_reserved_run` it or `release_reservation` it, or
    /// the slot leaks. This is the primitive behind the AMQP multi-match all-or-defer-
    /// all reservation: every matched SOP's capacity is held atomically before ANY of
    /// them produces a side effect, so a sibling engine grabbing a slot mid-batch can
    /// never leave a partial start (it makes one reservation fail → release-all +
    /// defer-all), only a safe requeue.
    pub(crate) fn reserve_run_slot(&mut self, sop_name: &str) -> Result<StartReservation> {
        self.enforce_admission(sop_name)?;

        let sop = self
            .get_sop(sop_name)
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"sop_name": sop_name})),
                    "SOP engine: sop not found"
                );
                anyhow::Error::msg(format!("SOP not found: {sop_name}"))
            })?
            .clone();

        if !self.can_start(sop_name) {
            bail!(
                "Cannot start SOP '{}': cooldown or concurrency limit reached",
                sop_name
            );
        }

        if sop.steps.is_empty() {
            bail!("SOP '{}' has no steps defined", sop_name);
        }

        let deterministic = sop.execution_mode == SopExecutionMode::Deterministic;
        self.run_counter += 1;
        let dur = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let epoch_ns = dur.as_nanos();
        let prefix = if deterministic { "det" } else { "run" };
        let run_id = format!("{prefix}-{epoch_ns}-{:04}", self.run_counter);
        let claim = self.claim_admission(&run_id, &sop)?;
        Ok(StartReservation {
            run_id,
            claim,
            sop,
            deterministic,
            decided_mode: None,
            decisions: std::collections::BTreeMap::new(),
        })
    }

    /// Release a reservation that will NOT be activated (a batch that could not fully
    /// reserve), freeing its exec slot for admission. Best-effort + logged, exactly
    /// like a park release: a swallowed failure only lets the reaper collect the claim
    /// later — no run was ever created, so there is no side effect to unwind.
    pub(crate) fn release_reservation(&self, reservation: StartReservation) {
        self.release_claim_best_effort(&reservation.claim);
    }

    /// Phase 2 of a start: convert a held reservation into a live run — build the run
    /// record, insert it, and dispatch its first step, rolling the reservation back
    /// (release the claim, drop the run) if that dispatch fails.
    pub(crate) fn activate_reserved_run(
        &mut self,
        reservation: StartReservation,
        event: SopEvent,
        initiator: Option<&str>,
        memory_owner: Option<zeroclaw_api::memory_traits::PrincipalScope>,
    ) -> Result<SopRunAction> {
        let StartReservation {
            run_id,
            claim,
            sop,
            deterministic,
            decided_mode,
            decisions,
        } = reservation;

        let run = SopRun {
            run_id: run_id.clone(),
            sop_name: sop.name.clone(),
            initiating_agent: initiator.map(str::to_string),
            memory_owner,
            trigger_event: event,
            frame_marker_id: new_marker_id(),
            status: SopRunStatus::Running,
            current_step: 1,
            total_steps: u32::try_from(sop.steps.len()).unwrap_or(u32::MAX),
            started_at: now_iso8601(),
            completed_at: None,
            failure_reason: None,
            step_results: Vec::new(),
            waiting_since: None,
            llm_calls_saved: 0,
            revision: 0,
            revision_base: 0,
            decided_mode,
            decisions,
        };
        let first_input = step_input_value(&run, 1);
        self.active_runs.insert(run_id.clone(), run);

        if deterministic {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                &format!(
                    "Deterministic SOP run {} started for '{}'",
                    run_id, sop.name
                )
            );
            match self.dispatch_deterministic_step(&run_id, &sop, 1, first_input) {
                Ok(action) => Ok(action),
                Err(e) => Err(self.rollback_failed_start(&run_id, &claim, e)),
            }
        } else {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                &format!("SOP run {} started for '{}'", run_id, sop.name)
            );
            match self.dispatch_llm_step(&run_id, &sop, 1, None) {
                Ok(action) => Ok(action),
                Err(e) => Err(self.rollback_failed_start(&run_id, &claim, e)),
            }
        }
    }

    pub fn advance_step(&mut self, run_id: &str, result: SopStepResult) -> Result<SopRunAction> {
        // A result is routed against this engine's copy of the run. If another
        // writer has since advanced or finished the run, routing it here would
        // promote from stale state, re-run later steps, and overwrite what the
        // record says ran. Adopt the stored record and refuse instead, unless
        // the record carries a control request for this attempt: the driver
        // must still record the completed result at the safe boundary.
        if let Some(stale) = self.adopt_if_stale(run_id)? {
            match self
                .active_runs
                .get(run_id)
                .map(|run| (run.status, run.current_step))
            {
                // A pause must not attach this result to a later loop visit.
                Some((SopRunStatus::PauseRequested, step))
                    if step == result.step_number
                        && stale
                            .downcast_ref::<StaleRunCopy>()
                            .is_some_and(StaleRunCopy::is_pause_of_current_attempt) => {}
                Some((SopRunStatus::CancelRequested, step)) if step == result.step_number => {}
                Some((SopRunStatus::CancelRequested, current)) => {
                    // The result is for a step the stored run has left, so it
                    // is not recorded; leave that on the run's trail.
                    self.record_transition_event(
                        run_id,
                        "step_result_stale",
                        Some(format!(
                            "result for step {} arrived while the run is on step {current}",
                            result.step_number
                        )),
                        ::serde_json::json!({
                            "step": result.step_number,
                            "current_step": current,
                        }),
                    );
                    return match self.finish_requested_cancellation(run_id)? {
                        Some(cancelled) => Ok(cancelled),
                        None => Err(self.refused(stale)),
                    };
                }
                _ => return Err(self.refused(stale)),
            }
        }
        let advanced = self.advance_current_step(run_id, result);
        self.finish_control_after_refused_write(run_id, advanced)
    }

    /// Route a result for the step this engine's copy of the run is on: the
    /// part of `advance_step` after its stale check.
    fn advance_current_step(
        &mut self,
        run_id: &str,
        result: SopStepResult,
    ) -> Result<SopRunAction> {
        let (sop_name, current_step_number) = {
            let run = self.active_runs.get(run_id).ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"run_id": run_id})),
                    "SOP engine: active run not found"
                );
                anyhow::Error::msg(format!("Active run not found: {run_id}"))
            })?;
            if run.status == SopRunStatus::PausedByOperator {
                bail!("Run {run_id} is paused by the operator");
            }
            if is_authored_park(run.status) {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "run_id": run_id,
                            "status": run.status.to_string(),
                            "step": run.current_step,
                        })),
                    "SOP engine: advance_step rejected — run is paused at a gate"
                );
                bail!(
                    "Run {run_id} is paused at a {} gate; resolve the gate through \
                     `resolve_gate` (WaitingApproval) or `approve_step` (PausedCheckpoint) \
                     before advancing with sop_advance",
                    run.status
                );
            }
            // A result belongs to the step that produced it. The run may have
            // moved on since that step was dispatched (a duplicate driver, a
            // stale engine copy, a retry that already re-ran the step), and
            // validating a late result against whatever step the run is on now
            // rejects or promotes the wrong step and misattributes the record.
            // Refuse it instead of routing it.
            if result.step_number != run.current_step {
                let expected = run.current_step;
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "run_id": run_id,
                            "current_step": expected,
                            "result_step": result.step_number,
                        })),
                    "SOP engine: advance_step rejected — result is for a step the run is not on"
                );
                self.record_transition_event(
                    run_id,
                    "step_result_stale",
                    Some(format!(
                        "result for step {} arrived while the run is on step {expected}",
                        result.step_number
                    )),
                    ::serde_json::json!({
                        "step": result.step_number,
                        "current_step": expected,
                    }),
                );
                bail!(
                    "Run {run_id} is on step {expected}; a result for step {} cannot advance it",
                    result.step_number
                );
            }
            (run.sop_name.clone(), run.current_step)
        };

        let sop = self
            .sops
            .iter()
            .find(|s| s.name == sop_name)
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"sop_name": sop_name})),
                    "SOP engine: sop no longer loaded (definition removed mid-run)"
                );
                anyhow::Error::msg(format!("SOP '{sop_name}' no longer loaded"))
            })?
            .clone();

        let current_step = sop
            .steps
            .get((current_step_number.saturating_sub(1)) as usize)
            .cloned()
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(
                            ::serde_json::json!({"sop_name": sop_name, "step": current_step_number})
                        ),
                    "SOP engine: step no longer exists (definition changed mid-run)"
                );
                anyhow::Error::msg(format!(
                    "SOP '{sop_name}' step {current_step_number} no longer exists (definition changed mid-run)"
                ))
            })?;

        if self.active_runs.get(run_id).is_some_and(|run| {
            run.status == SopRunStatus::Pending
                && pending_step_blocks_direct_advance(
                    &sop_for_run(&sop, run.decided_mode),
                    &current_step,
                    run_has_executed_step(run),
                )
        }) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "run_id": run_id,
                        "step": current_step.number,
                        "step_kind": current_step.kind.to_string(),
                    })),
                "SOP engine: advance_step rejected - pending run is blocked at a human gate"
            );
            bail!(
                "Run {run_id} is pending at gated step {}; wait for pending approval/checkpoint \
                 capacity and resolve the gate before advancing with sop_advance",
                current_step.number
            );
        }

        // Deterministic runs are driven through the dedicated piping path so the
        // same `sop_advance` tool advances every execution mode.
        if sop.execution_mode == SopExecutionMode::Deterministic {
            if result.status == SopStepStatus::Failed {
                self.record_step_result(run_id, result.clone())?;
                return self.route_recorded_step(
                    run_id,
                    &sop,
                    &current_step,
                    SopStepStatus::Failed,
                    true,
                    Some(retry_input_value(
                        self.active_runs.get(run_id).ok_or_else(|| {
                            anyhow::Error::msg(format!("Active run not found: {run_id}"))
                        })?,
                        current_step.number,
                    )),
                    Some(step_result_value(&result)),
                );
            }
            let piped = declared_step_output_value(&current_step, &result.output);
            return self.advance_deterministic_step(
                run_id,
                piped,
                Some((result.started_at.clone(), result.completed_at.clone())),
            );
        }

        let mut recorded = result.clone();
        if result.status == SopStepStatus::Completed {
            let output = declared_step_output_value(&current_step, &result.output);
            if let Err(reason) = self.validate_step_output(&current_step, &output) {
                let full_reason = format!(
                    "Step {} output schema validation failed: {reason}",
                    current_step.number
                );
                self.record_transition_event(
                    run_id,
                    "step_schema_reject",
                    Some(full_reason.clone()),
                    ::serde_json::json!({
                        "step": current_step.number,
                        "phase": "output",
                    }),
                );
                recorded.status = SopStepStatus::Failed;
                recorded.output = full_reason;
            } else if jsonish_value(&result.output) != output {
                // Canonicalize a schema-validated recovery at the model-output
                // boundary. Downstream piping, retry, replay, and persisted run
                // data re-parse the recorded text with the exact JSON-or-string
                // parser, so the record must hold whatever value validation
                // accepted — a fenced object recovered from prose and a
                // double-encoded object unwrapped from a JSON string both
                // differ from that re-parse until rewritten here.
                recorded.output = output.to_string();
            }
        }

        let retry_input = if recorded.status == SopStepStatus::Failed {
            Some(retry_input_value(
                self.active_runs
                    .get(run_id)
                    .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?,
                current_step.number,
            ))
        } else {
            None
        };

        self.record_step_result(run_id, recorded.clone())?;
        self.route_recorded_step(
            run_id,
            &sop,
            &current_step,
            recorded.status,
            false,
            retry_input,
            None,
        )
    }

    fn schema_input_failure_action(
        &mut self,
        run_id: &str,
        step: &SopStep,
        input: &Value,
    ) -> Result<Option<SopRunAction>> {
        self.schema_input_failure_reason(step, input)
            .map(|reason| self.fail_step_schema_validation(run_id, step.number, "input", reason))
            .transpose()
    }

    fn schema_input_failure_reason(&self, step: &SopStep, input: &Value) -> Option<String> {
        self.validate_step_input(step, input).err()
    }

    fn validate_step_input(&self, step: &SopStep, input: &Value) -> Result<(), String> {
        if !self.config.step_schema_enforce {
            return Ok(());
        }
        let Some(schema) = step
            .schema
            .as_ref()
            .and_then(|schema| schema.input.as_ref())
        else {
            return Ok(());
        };
        schema::validate_value(schema, input).map_err(|e| e.to_string())
    }

    fn validate_step_output(&self, step: &SopStep, output: &Value) -> Result<(), String> {
        if !self.config.step_schema_enforce {
            return Ok(());
        }
        let Some(schema) = step
            .schema
            .as_ref()
            .and_then(|schema| schema.output.as_ref())
        else {
            return Ok(());
        };
        schema::validate_value(schema, output).map_err(|e| e.to_string())
    }

    fn fail_step_schema_validation(
        &mut self,
        run_id: &str,
        step_number: u32,
        phase: &str,
        reason: String,
    ) -> Result<SopRunAction> {
        let reason = format!("Step {step_number} {phase} schema validation failed: {reason}");
        self.record_transition_event(
            run_id,
            "step_schema_reject",
            Some(reason.clone()),
            ::serde_json::json!({
                "step": step_number,
                "phase": phase,
            }),
        );
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "run_id": run_id,
                    "step": step_number,
                    "phase": phase,
                    "reason": reason,
                })),
            "SOP step schema validation failed"
        );
        self.finish_run(run_id, SopRunStatus::Failed, Some(reason))
    }

    fn gate_schema_failure_transition(
        &self,
        run_id: &str,
        step_number: u32,
        phase: &'static str,
        reason: String,
    ) -> Result<GateClearTransition> {
        self.active_runs
            .get(run_id)
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
        let reason = format!("Step {step_number} {phase} schema validation failed: {reason}");
        Ok(GateClearTransition::Terminal {
            status: SopRunStatus::Failed,
            reason: Some(reason.clone()),
            follow_up: Some(GateResolutionFollowUp::StepSchemaReject {
                step: step_number,
                phase,
                reason,
            }),
        })
    }

    fn record_step_result(&mut self, run_id: &str, result: SopStepResult) -> Result<()> {
        let run = self.active_runs.get_mut(run_id).ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"run_id": run_id})),
                "SOP engine: active run not found"
            );
            anyhow::Error::msg(format!("Active run not found: {run_id}"))
        })?;
        run.step_results.push(result);
        Ok(())
    }

    fn route_recorded_step(
        &mut self,
        run_id: &str,
        sop: &Sop,
        current_step: &SopStep,
        last_status: SopStepStatus,
        deterministic: bool,
        retry_input: Option<Value>,
        routed_input: Option<Value>,
    ) -> Result<SopRunAction> {
        if let Some(action) = self.finish_requested_cancellation(run_id)? {
            return Ok(action);
        }
        let decision =
            self.route_decision_after_recorded_step(run_id, sop, current_step, last_status)?;
        self.apply_route_decision(
            run_id,
            sop,
            current_step.number,
            decision,
            deterministic,
            retry_input,
            routed_input,
        )
    }

    fn route_decision_after_recorded_step(
        &self,
        run_id: &str,
        sop: &Sop,
        current_step: &SopStep,
        last_status: SopStepStatus,
    ) -> Result<NextStep> {
        let run = self
            .active_runs
            .get(run_id)
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;

        if last_status == SopStepStatus::Failed {
            let failed_executions = run
                .step_results
                .iter()
                .filter(|result| {
                    result.step_number == current_step.number
                        && result.status == SopStepStatus::Failed
                })
                .count()
                .try_into()
                .unwrap_or(u32::MAX);
            let retries_consumed = failed_executions.saturating_sub(1);
            let decision = route::failure::route_failure(
                &current_step.on_failure,
                retries_consumed,
                self.config.max_step_retries,
            );
            return Ok(match decision {
                NextStep::Fail(reason) if reason == "step failed" => {
                    let detail = run
                        .step_results
                        .iter()
                        .rev()
                        .find(|result| {
                            result.step_number == current_step.number
                                && result.status == SopStepStatus::Failed
                        })
                        .map(|result| result.output.as_str())
                        .unwrap_or("step failed");
                    NextStep::Fail(format!("Step {} failed: {detail}", current_step.number))
                }
                other => other,
            });
        }

        let run_data = RunData::from_step_results(&run.step_results).with_decisions(&run.decisions);
        Ok(route::resolve_next(&RouteCtx {
            sop,
            run,
            run_data: &run_data,
            last_status,
            max_step_visits: self.config.max_step_visits,
        }))
    }

    fn apply_route_decision(
        &mut self,
        run_id: &str,
        sop: &Sop,
        current_step_number: u32,
        decision: NextStep,
        deterministic: bool,
        retry_input: Option<Value>,
        routed_input: Option<Value>,
    ) -> Result<SopRunAction> {
        match decision {
            NextStep::Step(step_number) => {
                if let Some(action) = self.visit_bound_failure(run_id, step_number)? {
                    return Ok(action);
                }
                self.record_transition_event(
                    run_id,
                    "step_promoted",
                    None,
                    ::serde_json::json!({
                        "from_step": current_step_number,
                        "to_step": step_number,
                    }),
                );
                if deterministic {
                    let input = routed_input.unwrap_or_default();
                    self.dispatch_deterministic_step(run_id, sop, step_number, input)
                } else {
                    self.dispatch_llm_step(run_id, sop, step_number, None)
                }
            }
            NextStep::Retry => {
                if let Some(action) = self.visit_bound_failure(run_id, current_step_number)? {
                    return Ok(action);
                }
                self.record_transition_event(
                    run_id,
                    "step_retry",
                    None,
                    ::serde_json::json!({
                        "step": current_step_number,
                    }),
                );
                if deterministic {
                    self.dispatch_deterministic_step(
                        run_id,
                        sop,
                        current_step_number,
                        retry_input.unwrap_or_default(),
                    )
                } else {
                    self.dispatch_llm_step(run_id, sop, current_step_number, retry_input)
                }
            }
            NextStep::Complete => {
                if deterministic {
                    self.finish_deterministic_run(run_id)
                } else {
                    ::zeroclaw_log::record!(
                        INFO,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_attrs(::serde_json::json!({"run_id": run_id})),
                        "SOP run completed successfully"
                    );
                    self.finish_run(run_id, SopRunStatus::Completed, None)
                }
            }
            NextStep::Fail(reason) => self.finish_run(run_id, SopRunStatus::Failed, Some(reason)),
            NextStep::Wait(step_number) => Ok(self.mark_step_pending(
                run_id,
                sop,
                step_number,
                format!("step {step_number} dependencies not satisfied"),
            )),
        }
    }

    fn visit_bound_failure(
        &mut self,
        run_id: &str,
        step_number: u32,
    ) -> Result<Option<SopRunAction>> {
        let run = self
            .active_runs
            .get(run_id)
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
        if route::guard::within_visit_bound(run, step_number, self.config.max_step_visits) {
            return Ok(None);
        }

        Ok(Some(self.finish_run(
            run_id,
            SopRunStatus::Failed,
            Some(format!("step {step_number} visit limit reached")),
        )?))
    }

    /// Skip a conditional-part step whose decision says it does not apply to
    /// this run (`decide` answered no, or `unless_decided` named a step answered
    /// yes), record why, and continue with the next step in order — handing it
    /// this step's input, since a skipped step produces no output. Returns
    /// `None` when the step should run. Checked before any approval gate, so a
    /// skipped part never asks for approval.
    fn skip_for_decision(
        &mut self,
        run_id: &str,
        sop: &Sop,
        step: &SopStep,
        input_override: Option<Value>,
        deterministic: bool,
    ) -> Result<Option<SopRunAction>> {
        let (reason, input) = {
            let Some(run) = self.active_runs.get(run_id) else {
                return Ok(None);
            };
            let Some(reason) = decision_skip_reason(sop, step, &run.decisions) else {
                return Ok(None);
            };
            let input = input_override.unwrap_or_else(|| step_input_value(run, step.number));
            (reason, input)
        };
        let now = now_iso8601();
        self.record_step_result(
            run_id,
            SopStepResult {
                step_number: step.number,
                status: SopStepStatus::Skipped,
                output: reason.clone(),
                started_at: now.clone(),
                completed_at: Some(now),
                effective_agent: None,
                tool_calls: Vec::new(),
            },
        )?;
        self.record_transition_event(
            run_id,
            "step_skipped",
            Some(reason.clone()),
            ::serde_json::json!({"step": step.number, "status": "decision"}),
        );
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"run_id": run_id, "step": step.number})),
            &format!("SOP run {run_id}: {reason}")
        );
        let next = sop
            .steps
            .iter()
            .position(|s| s.number == step.number)
            .and_then(|i| sop.steps.get(i + 1))
            .map(|s| s.number);
        let action = match next {
            Some(next) if deterministic => {
                self.dispatch_deterministic_step(run_id, sop, next, input)?
            }
            Some(next) => self.dispatch_llm_step(run_id, sop, next, Some(input))?,
            None => self.apply_route_decision(
                run_id,
                sop,
                step.number,
                NextStep::Complete,
                deterministic,
                None,
                None,
            )?,
        };
        Ok(Some(action))
    }

    fn dispatch_llm_step(
        &mut self,
        run_id: &str,
        sop: &Sop,
        step_number: u32,
        input_override: Option<Value>,
    ) -> Result<SopRunAction> {
        let step = self.resolve_sop_step(sop, step_number)?;
        if let Some(action) = self.visit_bound_failure(run_id, step_number)? {
            return Ok(action);
        }

        if let Some(run) = self.active_runs.get_mut(run_id) {
            run.current_step = step_number;
            if run.status != SopRunStatus::PauseRequested {
                run.status = SopRunStatus::Running;
            }
            run.waiting_since = None;
        }

        if let Some(action) =
            self.skip_for_decision(run_id, sop, &step, input_override.clone(), false)?
        {
            return Ok(action);
        }

        let run_data = {
            let run = self
                .active_runs
                .get(run_id)
                .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
            RunData::from_step_results(&run.step_results)
        };
        if !route::eligible(&step, &run_data) {
            return Ok(self.mark_step_pending(
                run_id,
                sop,
                step.number,
                format!("step {} dependencies not satisfied", step.number),
            ));
        }

        let input = match input_override {
            Some(input) => input,
            None => {
                let run = self
                    .active_runs
                    .get(run_id)
                    .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
                step_input_value(run, step.number)
            }
        };
        if let Some(action) = self.schema_input_failure_action(run_id, &step, &input)? {
            return Ok(action);
        }

        let context = {
            let run = self
                .active_runs
                .get(run_id)
                .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
            format_step_context(sop, run, &step, &self.config)
        };
        // Upstream's resolve_step_action now forces approval whenever the
        // SOP-level mode needs it (strictly stronger than the old
        // approval_mode-conditional escalation), so the mode param is gone.
        let decided_mode = self.active_runs.get(run_id).and_then(|r| r.decided_mode);
        let run_started = self
            .active_runs
            .get(run_id)
            .is_some_and(run_has_executed_step);
        let sop = sop_for_run(sop, decided_mode);
        let action = resolve_step_action(
            self.execution_capability.as_ref(),
            &sop,
            &step,
            run_id.to_string(),
            context,
            run_started,
        );
        let parked_for_approval = matches!(action, SopRunAction::WaitApproval { .. });
        let has_prior_gate_presentation = parked_for_approval
            && self.run_events(run_id).is_ok_and(|events| {
                events.iter().any(|event| {
                    matches!(
                        event.kind.as_str(),
                        "gate_vote" | "gate_resolved" | "gate_escalated" | "gate_timed_out"
                    )
                })
            });

        // A1: free the exec slot while the run waits on a human - but only AFTER
        // the parked snapshot is durably persisted (else keep the claim, fail
        // closed).
        if parked_for_approval {
            if let Some(reason) = self.pending_pool_full_reason(&sop) {
                Self::log_pending_capacity_full(run_id, &reason);
                return Ok(self.mark_step_pending(run_id, &sop, step.number, reason));
            }
            if let Some(run) = self.active_runs.get_mut(run_id) {
                run.status = SopRunStatus::WaitingApproval;
                run.waiting_since = Some(now_iso8601());
                if run.revision > 0 || has_prior_gate_presentation {
                    run.revision += 1;
                }
            }
            match self.persist_parked_snapshot_then_release_claim(run_id) {
                // Deliver only after the parked snapshot is durable. A failed persist
                // keeps the claim and the maintenance retry issues the notice later.
                ParkPersistOutcome::Released => self.notify_park_request(run_id),
                ParkPersistOutcome::CapacityFull => {
                    let reason = self.pending_pool_capacity_raced_reason(&sop);
                    Self::log_pending_capacity_full(run_id, &reason);
                    return Ok(self.mark_step_pending(run_id, &sop, step.number, reason));
                }
                ParkPersistOutcome::PersistFailed => {
                    let reason =
                        format!("SOP '{}' park snapshot not yet durably persisted", sop.name);
                    return Ok(SopRunAction::Pending {
                        run_id: run_id.to_string(),
                        sop_name: sop.name.clone(),
                        step: step.number,
                        reason,
                    });
                }
                ParkPersistOutcome::Stale => return Err(self.drop_and_refuse(run_id)),
            }
        } else if let Some(parked) = self.park_if_requested(run_id)? {
            return Ok(parked);
        } else {
            self.persist_active_before_dispatch(run_id)?;
        }
        Ok(action)
    }

    /// Deliver the initial approval-request notice for a run that just parked at a
    /// policied gate, if that policy names a `request_route`. Best-effort: a run
    /// with no policy, a policy with no request route, or a delivery error all leave
    /// the (already-parked, already-durable) gate untouched.
    fn notify_park_request(&self, run_id: &str) {
        let Some(run) = self.get_run(run_id) else {
            return;
        };
        if !is_authored_park(run.status) {
            return;
        }
        let (sop_name, step, revision) = (run.sop_name.clone(), run.current_step, run.revision);
        // Edit/Revise resolve ONLY through the deterministic-checkpoint path
        // (`resolve_checkpoint`); a broker-owned approval gate refuses them
        // fail-closed. Offering the choices on a non-checkpoint park would
        // render buttons whose submissions are always rejected — the operator's
        // typed text silently lost behind a success-looking ack.
        let is_checkpoint = run.status == SopRunStatus::PausedCheckpoint;
        // The notice carries WHAT is being approved: the parked step's piped
        // input (trigger payload at step 1, previous step's output later) plus
        // the step's authored `- prompt:` template when it has one.
        let context = step_input_value(run, step);
        let step_def = self
            .resolve_active_run_sop(run_id)
            .ok()
            .and_then(|(_, sop)| self.resolve_sop_step(&sop, step).ok());
        let gate_prompt = step_def.as_ref().and_then(|s| s.gate_prompt.clone());
        // Input-bearing choices: Edit needs the step's `- edit:` declaration;
        // Revise needs an llm.generate predecessor and headroom under the cap.
        let edit_field = step_def
            .as_ref()
            .filter(|_| is_checkpoint)
            .and_then(|s| s.edit.as_deref())
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .map(str::to_string);
        let can_revise = is_checkpoint
            && revision.saturating_sub(run.revision_base) < MAX_GATE_REVISIONS
            && self.revisable_predecessor(run_id).is_some();
        let Some(policy_name) = self.current_step_policy_name(run_id) else {
            return;
        };
        let broker = self.approval_broker();
        if let Some(route) = broker.request_route(self.approval_config(), &policy_name) {
            broker.deliver_request(
                &route,
                &super::approval::GateNotice {
                    run_id,
                    sop_name: &sop_name,
                    step,
                    context: &context,
                    gate_prompt: gate_prompt.as_deref(),
                    revision,
                    edit_field: edit_field.as_deref(),
                    can_revise,
                },
            );
        }
    }

    fn dispatch_deterministic_step(
        &mut self,
        run_id: &str,
        sop: &Sop,
        step_number: u32,
        input: Value,
    ) -> Result<SopRunAction> {
        let step = self.resolve_sop_step(sop, step_number)?;
        if let Some(action) = self.visit_bound_failure(run_id, step_number)? {
            return Ok(action);
        }

        if let Some(run) = self.active_runs.get_mut(run_id) {
            run.current_step = step_number;
            if run.status != SopRunStatus::PauseRequested {
                run.status = SopRunStatus::Running;
            }
            run.waiting_since = None;
        }

        if let Some(action) =
            self.skip_for_decision(run_id, sop, &step, Some(input.clone()), true)?
        {
            return Ok(action);
        }

        self.resolve_deterministic_action(sop, run_id, &step, input)
    }

    fn resolve_sop_step(&self, sop: &Sop, step_number: u32) -> Result<SopStep> {
        sop.steps
            .iter()
            .find(|step| step.number == step_number)
            .cloned()
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(
                            ::serde_json::json!({"sop_name": sop.name, "step": step_number})
                        ),
                    "SOP engine: step no longer exists (definition changed mid-run)"
                );
                anyhow::Error::msg(format!(
                    "SOP '{}' step {step_number} no longer exists (definition changed mid-run)",
                    sop.name
                ))
            })
    }

    fn mark_step_pending(
        &mut self,
        run_id: &str,
        sop: &Sop,
        step_number: u32,
        reason: String,
    ) -> SopRunAction {
        self.mark_step_pending_with_persist(run_id, sop, step_number, reason, true)
    }

    fn mark_step_pending_with_persist(
        &mut self,
        run_id: &str,
        sop: &Sop,
        step_number: u32,
        reason: String,
        persist: bool,
    ) -> SopRunAction {
        self.clear_inline_driver(run_id);
        let now = now_iso8601();
        if let Some(run) = self.active_runs.get_mut(run_id) {
            run.current_step = step_number;
            run.status = SopRunStatus::Pending;
            run.waiting_since = Some(now.clone());
            let last_is_same_skip = run.step_results.last().is_some_and(|result| {
                result.step_number == step_number && result.status == SopStepStatus::Skipped
            });
            if !last_is_same_skip {
                run.step_results.push(SopStepResult {
                    step_number,
                    status: SopStepStatus::Skipped,
                    output: reason.clone(),
                    started_at: now.clone(),
                    completed_at: Some(now.clone()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                });
            }
        }
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({
                    "run_id": run_id,
                    "sop_name": sop.name,
                    "step": step_number,
                    "reason": reason,
                })),
            "SOP run pending on step dependencies"
        );
        self.record_transition_event(
            run_id,
            "step_skipped",
            Some(reason.clone()),
            ::serde_json::json!({
                "step": step_number,
                "status": "pending",
            }),
        );
        if persist {
            self.persist_active(run_id);
        }
        SopRunAction::Pending {
            run_id: run_id.to_string(),
            sop_name: sop.name.clone(),
            step: step_number,
            reason,
        }
    }

    fn gate_step_pending_transition(
        &mut self,
        run_id: &str,
        sop: &Sop,
        step_number: u32,
        reason: String,
    ) -> Result<GateClearTransition> {
        let now = now_iso8601();
        let run = self
            .active_runs
            .get_mut(run_id)
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
        run.current_step = step_number;
        run.status = SopRunStatus::Pending;
        run.waiting_since = Some(now.clone());
        let last_is_same_skip = run.step_results.last().is_some_and(|result| {
            result.step_number == step_number && result.status == SopStepStatus::Skipped
        });
        if !last_is_same_skip {
            run.step_results.push(SopStepResult {
                step_number,
                status: SopStepStatus::Skipped,
                output: reason.clone(),
                started_at: now.clone(),
                completed_at: Some(now),
                effective_agent: None,
                tool_calls: Vec::new(),
            });
        }

        Ok(GateClearTransition::Active {
            action: Box::new(SopRunAction::Pending {
                run_id: run_id.to_string(),
                sop_name: sop.name.clone(),
                step: step_number,
                reason: reason.clone(),
            }),
            follow_up: Some(GateResolutionFollowUp::StepSkipped {
                sop_name: sop.name.clone(),
                step: step_number,
                reason,
            }),
        })
    }

    fn record_gate_resolution_follow_up(&self, run_id: &str, follow_up: GateResolutionFollowUp) {
        match follow_up {
            GateResolutionFollowUp::StepSchemaReject {
                step,
                phase,
                reason,
            } => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "run_id": run_id,
                            "step": step,
                            "phase": phase,
                            "reason": reason.as_str(),
                        })),
                    "SOP step schema validation failed"
                );
                self.record_transition_event(
                    run_id,
                    "step_schema_reject",
                    Some(reason),
                    ::serde_json::json!({
                        "step": step,
                        "phase": phase,
                    }),
                );
            }
            GateResolutionFollowUp::StepSkipped {
                sop_name,
                step,
                reason,
            } => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "run_id": run_id,
                            "sop_name": sop_name,
                            "step": step,
                            "reason": reason.as_str(),
                        })),
                    "SOP run pending on step dependencies"
                );
                self.record_transition_event(
                    run_id,
                    "step_skipped",
                    Some(reason),
                    ::serde_json::json!({
                        "step": step,
                        "status": "pending",
                    }),
                );
            }
        }
    }

    fn finish_deterministic_run(&mut self, run_id: &str) -> Result<SopRunAction> {
        let saved = self
            .active_runs
            .get(run_id)
            .map(|run| run.llm_calls_saved)
            .unwrap_or(0);
        let action = self.finish_run(run_id, SopRunStatus::Completed, None)?;
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            &format!("Deterministic SOP run {run_id} completed ({saved} LLM calls saved)")
        );
        self.deterministic_savings.total_llm_calls_saved += saved;
        self.deterministic_savings.total_runs += 1;
        Ok(action)
    }

    /// Ask the driver to stop at its next safe boundary. The request owns
    /// the same execution slot until the next runnable step is durable.
    pub fn request_pause(&mut self, run_id: &str, actor: Option<String>) -> Result<()> {
        if let Some(stale) = self.adopt_if_stale(run_id)? {
            return Err(self.refused(stale));
        }
        let run = self
            .active_runs
            .get(run_id)
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
        match run.status {
            SopRunStatus::PauseRequested | SopRunStatus::PausedByOperator => return Ok(()),
            SopRunStatus::Running => {}
            status => bail!("Cannot pause run {run_id} in state {status}"),
        }
        // Mark the observer before the request write, which otherwise
        // renews the very lease maintenance must be able to see expire.
        let observing = !self
            .local_drivers
            .get(run_id)
            .is_some_and(LocalDriver::is_live)
            && self.observed_pauses.insert(run_id.to_owned());
        let saved = self.persist_operator_transition(
            run_id,
            SopRunStatus::PauseRequested,
            "run_pause_requested",
            actor,
        );
        if observing && saved.is_err() {
            self.observed_pauses.remove(run_id);
        }
        saved
    }

    fn operator_event(run: &SopRun, kind: &str, actor: Option<String>) -> SopEventRecord {
        SopEventRecord {
            run_id: run.run_id.clone(),
            seq: 0,
            ts: now_iso8601(),
            kind: kind.to_owned(),
            actor,
            reason: None,
            payload: serde_json::json!({"step": run.current_step}),
        }
    }

    fn persist_operator_transition(
        &mut self,
        run_id: &str,
        status: SopRunStatus,
        kind: &str,
        actor: Option<String>,
    ) -> Result<()> {
        let run = self
            .active_runs
            .get_mut(run_id)
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
        let prior = std::mem::replace(&mut run.status, status);
        let event = Self::operator_event(run, kind, actor);
        if let Err(error) = self.persist_active_with_gate_event(run_id, &event) {
            if let Some(run) = self.active_runs.get_mut(run_id) {
                run.status = prior;
            }
            return Err(error);
        }
        Ok(())
    }

    /// The driver may have yielded after receiving the next action.
    /// Check again under the engine lock before starting any work.
    pub(crate) fn before_driver_step(&mut self, run_id: &str) -> Result<Option<SopRunAction>> {
        let stale = self.adopt_if_stale(run_id)?;
        if let Some(cancelled) = self.finish_requested_cancellation(run_id)? {
            return Ok(Some(cancelled));
        }
        if let Some(stale) = stale
            && !stale
                .downcast_ref::<StaleRunCopy>()
                .is_some_and(StaleRunCopy::is_pause_of_current_attempt)
        {
            return Err(self.refused(stale));
        }
        if self
            .active_runs
            .get(run_id)
            .is_some_and(|run| run.status == SopRunStatus::PausedByOperator)
        {
            bail!("Run {run_id} is paused by the operator");
        }
        self.park_if_requested(run_id)
    }

    // Only called on the driver side. Authored gates and terminal routes
    // have priority over pausing the next executable step.
    fn park_if_requested(&mut self, run_id: &str) -> Result<Option<SopRunAction>> {
        let Some(run) = self.active_runs.get_mut(run_id) else {
            return Ok(None);
        };
        if run.status != SopRunStatus::PauseRequested {
            return Ok(None);
        }
        // A driver has reached this boundary locally. A failed park now
        // belongs to the pending-persist retry, not abandoned-run recovery.
        self.observed_pauses.remove(run_id);
        run.status = SopRunStatus::PausedByOperator;
        let sop_name = run.sop_name.clone();
        let step = run.current_step;
        let reason = match self.persist_parked_snapshot_then_release_claim(run_id) {
            ParkPersistOutcome::Released => "paused_by_operator",
            ParkPersistOutcome::PersistFailed => "operator pause awaiting durable storage",
            ParkPersistOutcome::Stale => {
                // A cancellation may supersede the pause after either the
                // pre-step check or the retry routing an already-finished step.
                // Adopt once and consume only the result fenced by that write.
                let mut stale = self.drop_and_refuse(run_id);
                self.restore_finished_step_for_cancel(run_id, &mut stale);
                return match self.finish_requested_cancellation(run_id)? {
                    Some(cancelled) => Ok(Some(cancelled)),
                    None => Err(stale),
                };
            }
            ParkPersistOutcome::CapacityFull => unreachable!("operator pauses are not approvals"),
        };
        Ok(Some(SopRunAction::Pending {
            run_id: run_id.to_owned(),
            sop_name,
            step,
            reason: reason.to_owned(),
        }))
    }

    /// Resume exactly the unexecuted step. Rebuild its action from the
    /// current definition, never reuse a saved execution witness.
    pub fn resume_operator_pause(
        &mut self,
        run_id: &str,
        actor: Option<String>,
    ) -> Result<SopRunAction> {
        if let Some(stale) = self.adopt_if_stale(run_id)? {
            return Err(self.refused(stale));
        }
        let (_, sop) = self.resolve_active_run_sop(run_id)?;
        let run = self
            .active_runs
            .get(run_id)
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
        if run.status != SopRunStatus::PausedByOperator || self.is_park_persist_pending(run_id) {
            bail!("Run {run_id} has no durable operator pause");
        }
        let step = self.resolve_sop_step(&sop, run.current_step)?;
        let deterministic = sop.execution_mode == SopExecutionMode::Deterministic;
        let sop = sop_for_run(&sop, run.decided_mode);
        if step.kind == SopStepKind::Checkpoint
            || !route::eligible(&step, &RunData::from_step_results(&run.step_results))
        {
            bail!("Run {run_id} cannot resume across a gate or missing dependency");
        }
        let input = match run.step_results.iter().rev().find(|r| !is_decision_skip(r)) {
            Some(last)
                if last.status == SopStepStatus::Failed && last.step_number == step.number =>
            {
                retry_input_value(run, step.number)
            }
            Some(last) if deterministic => step_result_value(last),
            _ => step_input_value(run, step.number),
        };
        self.validate_step_input(&step, &input)
            .map_err(anyhow::Error::msg)?;
        // A just-approved step may have been paused before its driver ran.
        // Re-present the gate rather than transferring old approval authority.
        if !deterministic && step_requires_approval_gate(&sop, &step, run_has_executed_step(run)) {
            if let Some(reason) = self.pending_pool_full_reason(&sop) {
                bail!("{reason}");
            }
            self.reacquire_claim_on_resume(run_id)?;
            return self.dispatch_llm_step(run_id, &sop, step.number, Some(input));
        }
        let action = if deterministic {
            SopRunAction::DeterministicStep {
                run_id: run_id.to_owned(),
                step,
                input,
            }
        } else {
            execute_step_action(
                self.execution_capability.as_ref(),
                &sop,
                &step,
                run_id.to_owned(),
                format_step_context(&sop, run, &step, &self.config),
            )
        };
        self.reacquire_claim_on_resume(run_id)?;
        if let Err(error) = self.persist_operator_transition(
            run_id,
            SopRunStatus::Running,
            "run_resumed_by_operator",
            actor,
        ) {
            self.release_claim_on_park(run_id);
            return Err(error);
        }
        self.note_step_dispatch(run_id);
        Ok(action)
    }

    /// Cancel an active run immediately without an operator-supplied reason.
    ///
    /// Internal callers use this only when no step is executing concurrently.
    /// Remotely initiated cancellation must use `cancel_run_idempotent`, which
    /// requests cancellation for a running step and preserves its claim until
    /// the driver reaches a boundary.
    pub fn cancel_run(&mut self, run_id: &str) -> Result<()> {
        self.cancel_run_with_reason_and_actor(run_id, None, None)
    }

    fn cancel_run_with_reason_and_actor(
        &mut self,
        run_id: &str,
        reason: Option<String>,
        actor: Option<String>,
    ) -> Result<()> {
        let current_step = self
            .active_runs
            .get(run_id)
            .map(|run| run.current_step)
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
        let event = SopEventRecord {
            run_id: run_id.to_string(),
            seq: 0,
            ts: now_iso8601(),
            kind: "run_cancelled".to_string(),
            actor,
            reason: reason.clone(),
            payload: ::serde_json::json!({ "step": current_step }),
        };
        self.finish_run_with_gate_event(run_id, SopRunStatus::Cancelled, reason, &event)?;
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"run_id": run_id})),
            "SOP run cancelled"
        );
        Ok(())
    }

    fn request_run_cancellation(
        &mut self,
        run_id: &str,
        reason: Option<String>,
        actor: Option<String>,
    ) -> Result<()> {
        let prior_run = self
            .active_runs
            .get(run_id)
            .cloned()
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
        let current_step = prior_run.current_step;
        let mut payload = serde_json::json!({ "step": current_step });
        if prior_run.status == SopRunStatus::PauseRequested {
            payload["superseded_pause_revision"] =
                serde_json::json!(self.run_revisions.lock().get(run_id).copied());
        }
        let event = SopEventRecord {
            run_id: run_id.to_string(),
            seq: 0,
            ts: now_iso8601(),
            kind: "run_cancel_requested".to_string(),
            actor,
            reason,
            payload,
        };
        if let Some(run) = self.active_runs.get_mut(run_id) {
            run.status = SopRunStatus::CancelRequested;
        }
        if let Err(source) = self.persist_active_with_gate_event(run_id, &event) {
            self.active_runs.insert(run_id.to_string(), prior_run);
            return Err(anyhow::Error::new(CancellationRequestPersistenceRetained {
                run_id: run_id.to_string(),
                source,
            }));
        }
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"run_id": run_id})),
            "SOP run cancellation requested"
        );
        Ok(())
    }

    /// Finish a previously requested cancellation at a driver-owned execution
    /// boundary. Actor and reason are resolved from the durable request event,
    /// avoiding a second in-memory source of truth.
    pub fn finish_requested_cancellation(&mut self, run_id: &str) -> Result<Option<SopRunAction>> {
        if self
            .active_runs
            .get(run_id)
            .is_none_or(|run| run.status != SopRunStatus::CancelRequested)
        {
            self.cancellation_finalization_ready.remove(run_id);
            return Ok(None);
        }
        self.cancellation_finalization_ready
            .insert(run_id.to_string());
        let request = self
            .run_events(run_id)?
            .into_iter()
            .rev()
            .find(|event| event.kind == "run_cancel_requested")
            .ok_or_else(|| {
                anyhow::Error::msg(format!(
                    "run {run_id} is cancel_requested but has no durable request event"
                ))
            })?;
        let mut last_error = None;
        for _ in 0..CANCELLATION_FINALIZE_ATTEMPTS {
            match self.cancel_run_with_reason_and_actor(
                run_id,
                request.reason.clone(),
                request.actor.clone(),
            ) {
                Ok(()) => {
                    last_error = None;
                    break;
                }
                Err(e) => {
                    // Another writer moved the run on: the same write will be
                    // refused again. Maintenance adopts the stored record.
                    let stale = err_is_stale_terminal_write(&e);
                    last_error = Some(e);
                    if stale {
                        break;
                    }
                }
            }
        }
        if let Some(e) = last_error {
            return Err(e);
        }
        Ok(Some(
            self.get_run(run_id)
                .map(|run| SopRunAction::Cancelled {
                    run_id: run.run_id.clone(),
                    sop_name: run.sop_name.clone(),
                })
                .ok_or_else(|| {
                    anyhow::Error::msg(format!("Run {run_id} not found after cancel"))
                })?,
        ))
    }

    /// Cancel a run by id, idempotently. Classifies the run under a single
    /// borrow of engine state (no intervening lookup that a concurrent
    /// completion could race) and reports:
    /// - `Ok(Some(Cancelled))` - the run was active and is now `Cancelled`.
    /// - `Ok(Some(AlreadyTerminal(status)))` - the run had already reached a
    ///   terminal status (a repeat cancel, or it finished normally first);
    ///   no second cancellation or audit event is recorded.
    /// - `Ok(None)` - no run with this id is known to the engine.
    /// - `Err(_)` - the terminal persist failed; see
    ///   `err_is_terminal_persistence_retained` to tell a retryable store
    ///   fault (the run stays active and claimed) from any other error.
    pub fn cancel_run_idempotent(
        &mut self,
        run_id: &str,
        reason: Option<String>,
        actor: Option<String>,
    ) -> Result<Option<CancelOutcome>> {
        // Decide against the stored record. A copy another writer has moved on
        // would fail this cancel at its write on every retry.
        let _ = self.adopt_if_stale(run_id)?;
        let Some(status) = self.active_runs.get(run_id).map(|run| run.status) else {
            return Ok(self
                .get_run(run_id)
                .map(|run| CancelOutcome::AlreadyTerminal(run.status)));
        };
        match status {
            SopRunStatus::CancelRequested => Ok(Some(CancelOutcome::AlreadyRequested)),
            SopRunStatus::Running | SopRunStatus::PauseRequested => {
                self.request_run_cancellation(run_id, reason, actor)?;
                Ok(Some(CancelOutcome::Requested))
            }
            SopRunStatus::Pending
            | SopRunStatus::WaitingApproval
            | SopRunStatus::PausedCheckpoint
            | SopRunStatus::PausedByOperator => {
                self.cancel_run_with_reason_and_actor(run_id, reason, actor)?;
                Ok(Some(CancelOutcome::Cancelled))
            }
            SopRunStatus::Completed | SopRunStatus::Failed | SopRunStatus::Cancelled => {
                Ok(Some(CancelOutcome::AlreadyTerminal(status)))
            }
        }
    }

    /// Settle a run whose driver was refused because the generation that owned
    /// it had already drained.
    ///
    /// Deliberately not [`Self::cancel_run_idempotent`]. That path is
    /// cooperative: a `Running` run becomes `CancelRequested` and stays active
    /// and claimed until a driver reaches its next boundary. This is the one
    /// case where no driver exists and none ever will, so waiting for a
    /// boundary is precisely the stall this prevents. The run therefore goes
    /// terminal immediately, through the same persistence path a normal
    /// cancellation uses — which is what releases the execution claim and stops
    /// a later engine rebuild from restoring it as `Running` and renewing the
    /// claim forever.
    ///
    /// `Cancelled` rather than `Failed`: the work was withdrawn before it ran,
    /// not attempted and failed. The reason travels on the durable
    /// `run_generation_drained` event rather than `failure_reason`, which the
    /// terminal path stamps only for genuine failures.
    ///
    /// Returns the status the run held before it was settled, or `None` when no
    /// active run carries this id — already terminal, or never started.
    pub fn settle_run_for_drained_generation(
        &mut self,
        run_id: &str,
    ) -> Result<Option<SopRunStatus>> {
        let Some((prior, current_step)) = self
            .active_runs
            .get(run_id)
            .map(|run| (run.status, run.current_step))
        else {
            return Ok(None);
        };
        let reason = "the daemon generation that started this run drained before its driver \
                      was admitted, so no driver exists to advance it"
            .to_string();
        let event = SopEventRecord {
            run_id: run_id.to_string(),
            seq: 0,
            ts: now_iso8601(),
            kind: "run_generation_drained".to_string(),
            actor: None,
            reason: Some(reason.clone()),
            payload: ::serde_json::json!({
                "step": current_step,
                "prior_status": prior.to_string(),
            }),
        };
        self.finish_run_with_gate_event(run_id, SopRunStatus::Cancelled, Some(reason), &event)?;
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"run_id": run_id})),
            "Settled a SOP run as cancelled: its generation drained before the driver was \
             admitted, so nothing would have advanced it"
        );
        Ok(Some(prior))
    }

    /// Settle a run whose driver a reload aborted before it finished.
    ///
    /// Teardown aborts a driver that overruns the drain deadline. Its run is
    /// still `Running` and claimed, and no driver will exist for it: the
    /// replacement generation restores active runs but does not start drivers
    /// for them, so without this the run would hold a concurrency slot
    /// indefinitely. It goes terminal here through the normal claim-releasing
    /// path, `Failed` because the step was underway and did not finish, with a
    /// durable `run_driver_aborted` event recording why. An unconsumed pause
    /// instead records `run_pause_request_lost`. A cancellation wins over both.
    ///
    /// A run parked at a gate, or already terminal, needs no settlement: parked
    /// runs are waiting on an operator, not a driver. Returns the prior status
    /// of a run it settled, or `None` when there was nothing to settle.
    pub fn settle_run_for_aborted_driver(&mut self, run_id: &str) -> Result<Option<SopRunStatus>> {
        let Some((prior, current_step)) = self
            .active_runs
            .get(run_id)
            .map(|run| (run.status, run.current_step))
        else {
            return Ok(None);
        };
        let status = match prior {
            SopRunStatus::Running | SopRunStatus::PauseRequested => SopRunStatus::Failed,
            SopRunStatus::CancelRequested => SopRunStatus::Cancelled,
            _ => return Ok(None),
        };
        let reason = if prior == SopRunStatus::PauseRequested {
            "driver lost before the requested pause reached a safe step boundary".to_string()
        } else {
            "the daemon reloaded while this run's driver was mid-step, and the \
                      driver was aborted at the drain deadline; nothing would have advanced it"
                .to_string()
        };
        let event = SopEventRecord {
            run_id: run_id.to_string(),
            seq: 0,
            ts: now_iso8601(),
            kind: if prior == SopRunStatus::PauseRequested {
                "run_pause_request_lost"
            } else {
                "run_driver_aborted"
            }
            .to_string(),
            actor: None,
            reason: Some(reason.clone()),
            payload: ::serde_json::json!({
                "step": current_step,
                "prior_status": prior.to_string(),
            }),
        };
        self.finish_run_with_gate_event(run_id, status, Some(reason), &event)?;
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "run_id": run_id,
                    "prior_status": prior.to_string(),
                })),
            "Settled a SOP run whose driver was aborted at reload, so nothing would have \
             advanced it"
        );
        Ok(Some(prior))
    }

    fn settle_run_for_rejected_execution(&mut self, run_id: &str) -> Result<Option<SopRunStatus>> {
        let Some((prior, current_step)) = self
            .active_runs
            .get(run_id)
            .map(|run| (run.status, run.current_step))
        else {
            return Ok(None);
        };
        if !matches!(
            prior,
            SopRunStatus::Running | SopRunStatus::PauseRequested | SopRunStatus::CancelRequested
        ) {
            return Ok(None);
        }
        let reason = "execution authority rejected this step before target execution, so the \
                      driver stopped and nothing will advance the run"
            .to_string();
        let event = SopEventRecord {
            run_id: run_id.to_string(),
            seq: 0,
            ts: now_iso8601(),
            kind: "run_execution_rejected".to_string(),
            actor: None,
            reason: Some(reason.clone()),
            payload: ::serde_json::json!({
                "step": current_step,
                "prior_status": prior.to_string(),
            }),
        };
        self.finish_run_with_gate_event(run_id, SopRunStatus::Cancelled, Some(reason), &event)?;
        Ok(Some(prior))
    }

    /// Settle a run no driver will advance, keeping ownership of the retry.
    ///
    /// On success any pending retry for the run is cleared. On failure the run
    /// is recorded for [`Self::run_maintenance_tick`] to settle again, so a
    /// transient store error cannot leave it `Running` and claimed with nobody
    /// left to write its terminal state. The error is still returned so the
    /// caller can report it.
    pub fn settle_orphaned_run(
        &mut self,
        run_id: &str,
        kind: OrphanedRunSettlement,
    ) -> Result<Option<SopRunStatus>> {
        self.settle_pending_run(run_id, Some(PendingSettlement::Driver(kind)))
    }

    fn settle_pending_run(
        &mut self,
        run_id: &str,
        initial: Option<PendingSettlement>,
    ) -> Result<Option<SopRunStatus>> {
        // Old drivers can outlive reload. Serialize the durable read and write
        // across engines, without holding the pending map through persistence.
        let queue = self.pending_orphan_settlements.clone();
        let _settlement = queue.settlement.lock();
        let Some(kind) = queue.pending.lock().get(run_id).cloned().or(initial) else {
            // Another generation already consumed this maintenance retry.
            return Ok(None);
        };
        let result = match &kind {
            PendingSettlement::ActivationRollback(terminal) => {
                self.settle_activation_rollback(terminal)
            }
            PendingSettlement::Driver(driver) => self
                .load_orphaned_run_for_settlement(run_id, *driver)
                .and_then(|needs_settlement| match (needs_settlement, driver) {
                    (false, _) => Ok(None),
                    (true, OrphanedRunSettlement::DrainedBeforeAdmission) => {
                        self.settle_run_for_drained_generation(run_id)
                    }
                    (
                        true,
                        OrphanedRunSettlement::DriverAborted
                        | OrphanedRunSettlement::AbandonedPause { .. },
                    ) => self.settle_run_for_aborted_driver(run_id),
                    (true, OrphanedRunSettlement::ExecutionRejected) => {
                        self.settle_run_for_rejected_execution(run_id)
                    }
                }),
        };
        if result.is_ok() {
            queue.pending.lock().remove(run_id);
        } else {
            queue.pending.lock().insert(run_id.to_string(), kind);
        }
        result
    }

    fn load_orphaned_run_for_settlement(
        &mut self,
        run_id: &str,
        kind: OrphanedRunSettlement,
    ) -> Result<bool> {
        // A restored cache can be stale even when populated: another generation
        // may already have settled this run through the shared queue.
        if let Some(stored) = self.store.load_run(run_id)? {
            if is_terminal_status(stored.run.status) {
                self.adopt_terminal_record(run_id, stored.run);
                return Ok(false);
            } else {
                // The old driver can finish parking and a successor can
                // resume between reservation and either the first read or
                // a retry. Never broaden a reservation to that successor.
                // A change after this read is fenced by the terminal CAS.
                let needs_settlement = match kind {
                    OrphanedRunSettlement::AbandonedPause { revision } => {
                        let request = matches!(
                            stored.run.status,
                            SopRunStatus::PauseRequested | SopRunStatus::CancelRequested
                        );
                        if request && stored.revision != revision {
                            self.observed_pauses.insert(run_id.to_owned());
                        }
                        request && stored.revision == revision
                    }
                    _ => {
                        matches!(
                            stored.run.status,
                            SopRunStatus::Running
                                | SopRunStatus::PauseRequested
                                | SopRunStatus::CancelRequested
                        ) || (kind == OrphanedRunSettlement::DrainedBeforeAdmission
                            && stored.run.status == SopRunStatus::Pending)
                    }
                };
                if needs_settlement || self.active_runs.contains_key(run_id) {
                    self.note_run_revision(run_id, stored.revision);
                    self.active_runs.insert(run_id.to_string(), stored.run);
                }
                return Ok(needs_settlement);
            }
        }
        // A cache entry alone cannot prove that a reservation is current.
        Ok(
            !matches!(kind, OrphanedRunSettlement::AbandonedPause { .. })
                && self.active_runs.contains_key(run_id),
        )
    }

    /// Hand this engine the retry for runs a previous engine could not settle.
    ///
    /// A reload retires the old generation, but its stragglers may still be
    /// settling through the shared queue. If their terminal write failed, the
    /// durable row is still
    /// `Running`, and restoring it here would renew its claim with no driver
    /// to advance it. Recording the runs here makes this engine's maintenance
    /// the owner of that terminal write.
    pub fn adopt_orphaned_run_settlements(
        &mut self,
        runs: impl IntoIterator<Item = (String, OrphanedRunSettlement)>,
    ) {
        let mut pending = self.pending_orphan_settlements.pending.lock();
        for (run_id, kind) in runs {
            pending
                .entry(run_id)
                .or_insert(PendingSettlement::Driver(kind));
        }
    }

    /// Retain the canonical retry queue even after its drivers were pruned.
    #[must_use]
    pub fn orphaned_run_settlement_queue(&self) -> OrphanedRunSettlementQueue {
        self.pending_orphan_settlements.clone()
    }

    /// Transfer retry ownership without losing writes from late old producers.
    pub fn adopt_orphaned_run_settlement_queue(&mut self, queue: OrphanedRunSettlementQueue) {
        let pending = self.pending_orphan_settlements.pending.lock().clone();
        self.pending_orphan_settlements = queue;
        let mut shared = self.pending_orphan_settlements.pending.lock();
        for (run_id, kind) in pending {
            shared.entry(run_id).or_insert(kind);
        }
    }

    /// Runs awaiting a retried terminal write, for callers and tests that need
    /// to see whether maintenance still owns one.
    #[must_use]
    pub fn has_pending_orphan_settlement(&self, run_id: &str) -> bool {
        self.pending_orphan_settlements
            .pending
            .lock()
            .contains_key(run_id)
    }

    // Reload restores the parked snapshot before inheriting the retry queue.
    // Until cancellation settles, that snapshot cannot authorize a transition.
    fn activation_rollback_pending(&self, run_id: &str) -> bool {
        matches!(
            self.pending_orphan_settlements.pending.lock().get(run_id),
            Some(PendingSettlement::ActivationRollback(_))
        )
    }

    fn retry_pending_orphan_settlements(&mut self) -> usize {
        let pending: Vec<_> = self
            .pending_orphan_settlements
            .pending
            .lock()
            .keys()
            .cloned()
            .collect();
        let mut settled = 0;
        for run_id in pending {
            match self.settle_pending_run(&run_id, None) {
                Ok(Some(_)) => settled += 1,
                Ok(None) => {}
                Err(error) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "run_id": run_id,
                                "error": error.to_string(),
                            })),
                        "SOP maintenance: settling a run no driver will advance failed again; \
                         it stays owned for the next pass"
                    );
                }
            }
        }
        settled
    }

    pub fn approve_step(&mut self, run_id: &str) -> Result<SopRunAction> {
        self.refuse_stale_gate_copy(run_id)?;
        self.resume_checkpoint(run_id, None)
    }

    /// Resume a run paused at a deterministic checkpoint, optionally amending one
    /// field of the piped value first (`amend = (field, text)`, the operator-edited
    /// draft). The amended value becomes the checkpoint's recorded output, so the
    /// human-approved text flows downstream while the predecessor step keeps the
    /// model's original.
    fn resume_checkpoint(
        &mut self,
        run_id: &str,
        amend: Option<(String, String)>,
    ) -> Result<SopRunAction> {
        self.resume_checkpoint_inner(run_id, amend, false)
    }

    fn resume_checkpoint_inner(
        &mut self,
        run_id: &str,
        amend: Option<(String, String)>,
        claim_already_reacquired: bool,
    ) -> Result<SopRunAction> {
        let status = self
            .active_runs
            .get(run_id)
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"run_id": run_id})),
                    "SOP engine: active run not found"
                );
                anyhow::Error::msg(format!("Active run not found: {run_id}"))
            })?
            .status;

        if status != SopRunStatus::PausedCheckpoint {
            bail!("Run {run_id} is not paused at a checkpoint (status: {status})");
        }

        // Refuse to resume while the checkpoint's parked snapshot has not yet
        // been durably persisted (see `is_park_persist_pending`'s doc): the kept
        // claim predates this attempt, and reacquiring on top of it would give a
        // later rollback or a maintenance retry no way to distinguish "freshly
        // reacquired" from "pre-existing, must survive."
        if self.is_park_persist_pending(run_id) {
            bail!(
                "Run {run_id} cannot resume: its parked checkpoint snapshot is not yet durably persisted (retrying)"
            );
        }

        // Pre-flight the same SOP/step lookups `advance_deterministic_step` performs
        // BEFORE reacquiring the claim or mutating the run: a definition removed or
        // shrunk while parked must fail closed with the run left at
        // `PausedCheckpoint` (re-resolvable), not stranded in `Running` holding a
        // claim it can never advance.
        self.can_advance_deterministic_step(run_id)?;

        // A1: fail-closed - re-acquire the exec claim released when this run parked
        // BEFORE flipping it to Running; if it cannot, abort and leave the run paused
        // (re-resolvable) rather than execute uncounted.
        if !claim_already_reacquired {
            self.reacquire_claim_on_resume(run_id)?;
        }
        // A deterministic run paused at a checkpoint resumes through the
        // deterministic piping path: the checkpoint step is recorded as
        // completed and its input (the previous step's output — or, for a
        // checkpoint parked at step 1, the trigger payload) is piped forward.
        // Same step-1 mapping as `step_input_value`; `.last()` alone starved an
        // intake-gate pipeline (checkpoint BEFORE the first work step) of its
        // trigger payload.
        let run = self
            .active_runs
            .get_mut(run_id)
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
        let mut piped = step_input_value(run, run.current_step);
        // Operator amendment: replace the declared editable field BEFORE any run
        // mutation, so a non-amendable input (pre-flighted by
        // `can_amend_checkpoint`, so defensive here) leaves the run parked.
        if let Some((field, text)) = amend {
            match piped.as_object_mut() {
                Some(map) => {
                    map.insert(field, serde_json::Value::String(text));
                }
                None => {
                    self.release_claim_on_park(run_id);
                    bail!(
                        "Run {run_id} checkpoint input is not a JSON object; \
                         cannot amend field '{field}'"
                    );
                }
            }
        }
        let run = self
            .active_runs
            .get_mut(run_id)
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
        let prior_waiting_since = run.waiting_since.clone();
        run.status = SopRunStatus::Running;
        run.waiting_since = None;
        match self.advance_deterministic_step(run_id, piped, None) {
            Ok(action) => self.drive_inline_capability_tail(run_id, action),
            Err(e) => {
                // Defensive: the pre-flight above validated the same lookups under
                // this lock, so this is unreachable in practice. If the advance
                // still fails, roll the run back to `PausedCheckpoint` and release
                // the just-reacquired claim so a run that made no progress does not
                // get stuck in `Running` holding a leaked exec slot. A stale copy
                // has already adopted the stored record; leave that in place.
                if !err_is_stale_run_copy(&e)
                    && let Some(run) = self.active_runs.get_mut(run_id)
                {
                    run.status = SopRunStatus::PausedCheckpoint;
                    run.waiting_since = prior_waiting_since;
                }
                self.release_claim_on_park(run_id);
                Err(e)
            }
        }
    }

    /// The `- edit:` field the run's current checkpoint step declares, or why an
    /// amend cannot apply. Resolved under the engine lock at resolution time, so
    /// the field an operator edits is always the step's live declaration.
    fn checkpoint_edit_field(&self, run_id: &str) -> Result<String> {
        let (_, sop) = self.resolve_active_run_sop(run_id)?;
        let current_step = self
            .active_runs
            .get(run_id)
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?
            .current_step;
        let step = self.resolve_sop_step(&sop, current_step)?;
        step.edit
            .as_deref()
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                anyhow::Error::msg(format!(
                    "SOP '{}' step {current_step} does not declare an editable field \
                     (`- edit:`); an amend cannot apply",
                    sop.name
                ))
            })
    }

    /// Pre-flight an `Amend` WITHOUT mutating anything: the step must declare an
    /// editable field and the checkpoint's piped value must be a JSON object the
    /// field can replace into.
    fn can_amend_checkpoint(&self, run_id: &str) -> Result<()> {
        self.checkpoint_edit_field(run_id)?;
        let run = self
            .active_runs
            .get(run_id)
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
        if !step_input_value(run, run.current_step).is_object() {
            bail!(
                "Run {run_id} checkpoint input is not a JSON object; \
                 there is no field an amend could replace"
            );
        }
        Ok(())
    }

    /// The step a `Revise` would re-run: the last COMPLETED step before the
    /// checkpoint, but only when it is an `llm.generate` capability (the only
    /// step kind a re-draft is meaningful for). `None` = this gate is not
    /// revisable.
    fn revisable_predecessor(&self, run_id: &str) -> Option<u32> {
        let run = self.get_run(run_id)?;
        let pred = run
            .step_results
            .iter()
            .rev()
            .find(|r| r.status == SopStepStatus::Completed && r.step_number < run.current_step)?
            .step_number;
        let (_, sop) = self.resolve_active_run_sop(run_id).ok()?;
        let step = self.resolve_sop_step(&sop, pred).ok()?;
        (step.kind == SopStepKind::Capability && step.capability_id() == Some("llm.generate"))
            .then_some(pred)
    }

    /// Pre-flight a `Revise` WITHOUT mutating anything: the revision cap has not
    /// been reached and the gate has an `llm.generate` predecessor to re-run.
    fn can_revise_checkpoint(&self, run_id: &str) -> Result<()> {
        let run = self
            .get_run(run_id)
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
        // Per-GATE budget: presentations spent at THIS gate, not run-wide
        // (`revision` also advances when a later gate first parks).
        if run.revision.saturating_sub(run.revision_base) >= MAX_GATE_REVISIONS {
            bail!(
                "Run {run_id} has reached this gate's revision limit ({MAX_GATE_REVISIONS}); \
                 approve, edit, or deny the current draft"
            );
        }
        if self.revisable_predecessor(run_id).is_none() {
            bail!(
                "Run {run_id} has no llm.generate predecessor step to re-run; \
                 this gate is not revisable"
            );
        }
        Ok(())
    }

    /// Re-run the checkpoint's predecessor `llm.generate` step with the operator's
    /// guidance framed as reviewer feedback, replace the recorded draft, bump the
    /// gate revision, and re-present the gate. The run never leaves
    /// `PausedCheckpoint`: a failed re-draft keeps the OLD draft parked and
    /// answerable. The caller commits the new snapshot and ledger event together.
    /// The model call blocks under the engine lock — the same tradeoff as a normal
    /// `llm.generate` step.
    fn revise_checkpoint_draft(&mut self, run_id: &str, guidance: &str) -> Result<()> {
        let (_, sop) = self.resolve_active_run_sop(run_id)?;
        let pred_number = self.revisable_predecessor(run_id).ok_or_else(|| {
            anyhow::Error::msg(format!(
                "Run {run_id} has no llm.generate predecessor step to re-run"
            ))
        })?;
        let pred_step = self.resolve_sop_step(&sop, pred_number)?;
        let piped = {
            let run = self
                .get_run(run_id)
                .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
            replay_input_for_step(run, pred_number)
        };

        // The guidance rides in the step's STATIC config plane (alongside the
        // authored instruction), NOT the untrusted payload frame: it comes from
        // an authenticated approver, and it must be able to steer the redraft.
        let mut step = pred_step.clone();
        let mut configured = step
            .capability_input
            .take()
            .unwrap_or_else(|| serde_json::json!({}));
        if let Some(object) = configured.as_object_mut() {
            object.insert(
                "revision_feedback".to_string(),
                serde_json::Value::String(guidance.to_string()),
            );
        }
        step.capability_input = Some(configured);

        // The re-draft is real work: hold an exec slot for its duration (the run
        // released its slot when it parked).
        self.reacquire_claim_on_resume(run_id)?;
        let ctx = super::capability::CapabilityContext {
            run_id: run_id.to_string(),
            sop_name: sop.name.clone(),
            step_number: pred_number,
            sop_location: sop.location.clone(),
        };
        let result = self.capabilities.execute_step(ctx, &step, piped);
        self.metrics.record_capability_executed(&sop.name);

        let output = match result {
            Ok(r) if r.success => match self.validate_step_output(&pred_step, &r.output) {
                Ok(()) => r.output,
                Err(reason) => {
                    self.release_claim_on_park(run_id);
                    bail!(
                        "Run {run_id} revised draft failed step {pred_number}'s output \
                         schema (previous draft kept): {reason}"
                    );
                }
            },
            Ok(r) => {
                self.release_claim_on_park(run_id);
                bail!(
                    "Run {run_id} re-draft failed (previous draft kept): {}",
                    r.error
                        .unwrap_or_else(|| "capability returned failure".to_string())
                );
            }
            Err(e) => {
                self.release_claim_on_park(run_id);
                bail!("Run {run_id} re-draft failed (previous draft kept): {e}");
            }
        };

        {
            let run = self
                .active_runs
                .get_mut(run_id)
                .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
            if let Some(recorded) = run
                .step_results
                .iter_mut()
                .rev()
                .find(|r| r.step_number == pred_number && r.status == SopStepStatus::Completed)
            {
                recorded.output = output.to_string();
                recorded.completed_at = Some(now_iso8601());
            }
            run.revision += 1;
            run.waiting_since = Some(now_iso8601());
        }

        Ok(())
    }

    /// Apply a revise decision while preserving the current store contract: the
    /// new parked draft and its gate-resolution event commit together, or the
    /// in-memory run rolls back to the previous answerable draft.
    fn revise_checkpoint_with_principal(
        &mut self,
        run_id: &str,
        guidance: &str,
        decision: super::approval::ApprovalDecision,
        principal: super::approval::ApprovalPrincipal,
    ) -> Result<()> {
        let prior_run = self
            .active_runs
            .get(run_id)
            .cloned()
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
        if prior_run.status != SopRunStatus::PausedCheckpoint {
            bail!(
                "Run {run_id} is not paused at a checkpoint (status: {})",
                prior_run.status
            );
        }
        if self.is_park_persist_pending(run_id) {
            bail!(
                "Run {run_id} cannot re-draft: its parked checkpoint snapshot is not yet \
                 durably persisted (retrying)"
            );
        }
        self.can_revise_checkpoint(run_id)?;
        let (_, sop) = self.resolve_active_run_sop(run_id)?;
        self.revise_checkpoint_draft(run_id, guidance)?;

        let event = super::approval::GateLedgerEntry {
            run_id: run_id.to_string(),
            step: prior_run.current_step,
            gate_revision: Some(prior_run.revision),
            checkpoint_revision: Some(prior_run.revision),
            decision_identity: super::approval::broker::checkpoint_decision_identity(&decision)
                .map(|(_, identity)| identity),
            kind: super::approval::GateEventKind::Resolved,
            decision: Some(decision),
            principal,
            ts: now_iso8601(),
        }
        .into_event_record();
        if let Err(e) = self.persist_active_with_gate_event(run_id, &event) {
            self.active_runs.insert(run_id.to_string(), prior_run);
            self.release_claim_on_park(run_id);
            return Err(e);
        }

        // The run store is authoritative. Refresh the rehydration artifact after
        // the atomic store write, then release the temporary execution claim and
        // present the versioned replacement prompt.
        if let Err(e) = self.persist_deterministic_state(run_id, &sop, true) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"run_id": run_id, "error": e.to_string()})),
                "SOP engine: revised state-file refresh failed (run store remains authoritative)"
            );
        }
        self.release_claim_on_park(run_id);
        self.notify_park_request(run_id);
        Ok(())
    }

    /// Pre-flight ONLY the fallible SOP/step lookups that
    /// `advance_deterministic_step` performs for `run_id`'s current step, WITHOUT
    /// reacquiring a claim, mutating the run, or persisting anything.
    ///
    /// `approve_step` calls this BEFORE it reacquires the exec claim and flips the
    /// run to `Running`, so a checkpoint resume whose SOP was removed or shrunk
    /// while parked fails closed here - with the run left untouched at
    /// `PausedCheckpoint` - instead of after the mutation, which would otherwise
    /// strand the run in `Running`, holding a claim, with no way to make progress.
    pub(crate) fn can_advance_deterministic_step(&self, run_id: &str) -> Result<()> {
        let (_, sop) = self.resolve_active_run_sop(run_id)?;
        let current_step = self
            .active_runs
            .get(run_id)
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?
            .current_step;
        self.resolve_sop_step(&sop, current_step)?;
        Ok(())
    }

    /// Pre-flight ONLY the fallible lookups that `clear_waiting_gate` performs
    /// (the SOP is still loaded and the waiting step still resolves by number),
    /// WITHOUT reacquiring a claim, mutating the run, or persisting anything.
    ///
    /// `resolve_gate` calls this BEFORE it reacquires the exec claim and appends
    /// the immutable `gate_resolved` ledger row, so a run whose SOP was removed or
    /// shrunk while it sat parked fails closed here - with no claim reacquired and
    /// no false "resolved" audit row - instead of after the ledger append, which
    /// would otherwise leave a durable `gate_resolved` row for a still-waiting gate
    /// AND leak the reacquired exec slot. Runs under the engine mutex, so the
    /// lookups it validates cannot change before `clear_waiting_gate` re-runs them.
    pub(crate) fn can_clear_waiting_gate(&self, run_id: &str) -> Result<()> {
        let (sop_name, current_step) = {
            let run = self
                .active_runs
                .get(run_id)
                .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
            (run.sop_name.clone(), run.current_step)
        };
        let sop = self
            .sops
            .iter()
            .find(|s| s.name == sop_name)
            .ok_or_else(|| anyhow::Error::msg(format!("SOP '{sop_name}' no longer loaded")))?;
        self.resolve_sop_step(sop, current_step)?;
        Ok(())
    }

    /// Resolve a checkpoint decision (`PausedCheckpoint`). `Approve` resumes the
    /// success path (records the checkpoint `Completed`, pipes forward down
    /// `routing.next`); `Deny` takes the failure path (records the checkpoint
    /// `Failed` and routes through the step's `on_failure`, exactly like a step
    /// that failed execution). This is the single entry point for both outcomes;
    /// callers never branch on status. `approve_step` is the `Approve`-only alias.
    pub fn decide_checkpoint(
        &mut self,
        run_id: &str,
        decision: super::approval::ApprovalDecision,
    ) -> Result<SopRunAction> {
        self.refuse_stale_gate_copy(run_id)?;
        match decision {
            super::approval::ApprovalDecision::Approve => self.approve_step(run_id),
            super::approval::ApprovalDecision::Deny { reason } => {
                self.deny_checkpoint(run_id, reason)
            }
            super::approval::ApprovalDecision::Amend { .. }
            | super::approval::ApprovalDecision::Revise { .. } => {
                bail!(
                    "checkpoint edit and revise decisions must resolve through the approval broker"
                )
            }
        }
    }

    /// Apply a broker-authorized checkpoint decision and persist the resulting run
    /// state together with the approver audit row. The run store is the durable
    /// source of truth for both surfaces, so a failed combined write leaves the
    /// checkpoint parked with no false resolution event.
    fn decide_checkpoint_with_principal(
        &mut self,
        run_id: &str,
        decision: super::approval::ApprovalDecision,
        principal: super::approval::ApprovalPrincipal,
        drive_inline_capability_tail: bool,
    ) -> Result<SopRunAction> {
        let prior_run = self
            .active_runs
            .get(run_id)
            .cloned()
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
        if prior_run.status != SopRunStatus::PausedCheckpoint {
            bail!(
                "Run {run_id} is not paused at a checkpoint (status: {})",
                prior_run.status
            );
        }
        if self.is_park_persist_pending(run_id) {
            bail!(
                "Run {run_id} cannot resolve: its parked checkpoint snapshot is not yet durably persisted (retrying)"
            );
        }

        if matches!(decision, super::approval::ApprovalDecision::Revise { .. }) {
            bail!("checkpoint revise decisions use the revision persistence path")
        }
        if matches!(decision, super::approval::ApprovalDecision::Amend { .. }) {
            self.can_amend_checkpoint(run_id)?;
        }

        let (_, sop) = self.resolve_active_run_sop(run_id)?;
        let current_step = self.resolve_sop_step(&sop, prior_run.current_step)?;
        let mut piped = step_input_value(&prior_run, current_step.number);
        if let super::approval::ApprovalDecision::Amend { text } = &decision {
            let field = self.checkpoint_edit_field(run_id)?;
            let Some(object) = piped.as_object_mut() else {
                bail!(
                    "Run {run_id} checkpoint input is not a JSON object; cannot amend field '{field}'"
                );
            };
            object.insert(field, serde_json::Value::String(text.clone()));
        }
        let (status, recorded_output, routed_output, started_at, completed_at) = match &decision {
            super::approval::ApprovalDecision::Approve
            | super::approval::ApprovalDecision::Amend { .. } => (
                SopStepStatus::Completed,
                piped.to_string(),
                piped,
                prior_run.started_at.clone(),
                Some(now_iso8601()),
            ),
            super::approval::ApprovalDecision::Deny { reason } => {
                if let super::step_contract::StepFailure::Goto { step } = &current_step.on_failure {
                    self.resolve_sop_step(&sop, *step)?;
                }
                let detail = reason
                    .clone()
                    .unwrap_or_else(|| "checkpoint denied by operator".to_string());
                let now = now_iso8601();
                (
                    SopStepStatus::Failed,
                    detail.clone(),
                    serde_json::Value::String(detail),
                    now.clone(),
                    Some(now),
                )
            }
            super::approval::ApprovalDecision::Revise { .. } => {
                bail!("checkpoint revise decisions use the revision persistence path")
            }
        };

        let retries_consumed = prior_run
            .step_results
            .iter()
            .filter(|result| {
                result.step_number == current_step.number && result.status == SopStepStatus::Failed
            })
            .count()
            .try_into()
            .unwrap_or(u32::MAX);
        let denial_terminates = matches!(decision, super::approval::ApprovalDecision::Deny { .. })
            && matches!(
                route::failure::route_failure(
                    &current_step.on_failure,
                    retries_consumed,
                    self.config.max_step_retries,
                ),
                NextStep::Fail(_)
            );
        if denial_terminates {
            self.reacquire_claim_uncapped(run_id)?;
            if let Err(e) = self
                .store
                .mark_claim_retained_after_terminal_rollback(run_id)
            {
                self.release_claim_on_park(run_id);
                return Err(anyhow::Error::msg(format!(
                    "failed to persist terminal-rollback claim marker for run {run_id}: {e}"
                )));
            }
        } else {
            self.reacquire_claim_on_resume(run_id)?;
        }

        if let Some(run) = self.active_runs.get_mut(run_id) {
            run.status = SopRunStatus::Running;
            run.waiting_since = None;
            run.step_results.push(SopStepResult {
                step_number: current_step.number,
                status,
                output: recorded_output,
                started_at,
                completed_at,
                effective_agent: None,
                tool_calls: Vec::new(),
            });
        }

        let mut routed_status = status;
        if status == SopStepStatus::Completed {
            if let Err(reason) = self.validate_step_output(&current_step, &routed_output) {
                routed_status = SopStepStatus::Failed;
                let full_reason = format!(
                    "Step {} output schema validation failed: {reason}",
                    current_step.number
                );
                if let Some(recorded) = self
                    .active_runs
                    .get_mut(run_id)
                    .and_then(|run| run.step_results.last_mut())
                {
                    recorded.status = SopStepStatus::Failed;
                    recorded.output = full_reason;
                }
            } else if let Some(run) = self.active_runs.get_mut(run_id) {
                run.llm_calls_saved += 1;
            }
        }

        let route = match self.route_decision_after_recorded_step(
            run_id,
            &sop,
            &current_step,
            routed_status,
        ) {
            Ok(route) => route,
            Err(e) => {
                self.restore_prior_run(run_id, prior_run, &e);
                if !denial_terminates {
                    self.release_claim_on_park(run_id);
                }
                return Err(e);
            }
        };
        let event = super::approval::GateLedgerEntry {
            run_id: run_id.to_string(),
            step: current_step.number,
            gate_revision: Some(prior_run.revision),
            checkpoint_revision: Some(prior_run.revision),
            decision_identity: super::approval::broker::checkpoint_decision_identity(&decision)
                .map(|(_, identity)| identity),
            kind: super::approval::GateEventKind::Resolved,
            decision: Some(decision),
            principal,
            ts: now_iso8601(),
        }
        .into_event_record();

        match route {
            NextStep::Complete => {
                let saved = self
                    .active_runs
                    .get(run_id)
                    .map(|run| run.llm_calls_saved)
                    .unwrap_or(0);
                match self.finish_run_with_gate_event(run_id, SopRunStatus::Completed, None, &event)
                {
                    Ok(action) => {
                        self.deterministic_savings.total_llm_calls_saved += saved;
                        self.deterministic_savings.total_runs += 1;
                        Ok(action)
                    }
                    Err(e) => {
                        self.restore_prior_run(run_id, prior_run, &e);
                        if !denial_terminates {
                            self.release_claim_on_park(run_id);
                        }
                        Err(e)
                    }
                }
            }
            NextStep::Fail(reason) => match self.finish_run_with_gate_event(
                run_id,
                SopRunStatus::Failed,
                Some(reason),
                &event,
            ) {
                Ok(action) => Ok(action),
                Err(e) => {
                    self.restore_prior_run(run_id, prior_run, &e);
                    if !denial_terminates {
                        self.release_claim_on_park(run_id);
                    }
                    Err(e)
                }
            },
            next => {
                if let Err(e) = self.persist_active_with_gate_event(run_id, &event) {
                    self.active_runs.insert(run_id.to_string(), prior_run);
                    self.release_claim_on_park(run_id);
                    return Err(e);
                }
                let action = self.apply_route_decision(
                    run_id,
                    &sop,
                    current_step.number,
                    next,
                    true,
                    Some(retry_input_value(&prior_run, current_step.number)),
                    Some(routed_output),
                )?;
                // Checkpoint decisions are an established synchronous engine API:
                // callers and durable-effect tests expect an authorized capability
                // tail to finish before the broker outcome is returned. Shared
                // dashboard/manual execution instead uses the async executor, which
                // advances one action per lock acquisition.
                if drive_inline_capability_tail {
                    self.drive_inline_capability_tail(run_id, action)
                } else {
                    Ok(action)
                }
            }
        }
    }

    /// Failure path for a denied checkpoint: record the checkpoint step `Failed`
    /// and route through its `on_failure` policy via the shared deterministic
    /// record-and-route chokepoint. `Goto` reaches the authored failure step;
    /// the default `Fail` terminates the run `Failed`. Mirrors `approve_step`'s
    /// guard so a wrong-status or missing run fails closed with the gate intact.
    fn deny_checkpoint(&mut self, run_id: &str, reason: Option<String>) -> Result<SopRunAction> {
        let status = self
            .active_runs
            .get(run_id)
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"run_id": run_id})),
                    "SOP engine: active run not found"
                );
                anyhow::Error::msg(format!("Active run not found: {run_id}"))
            })?
            .status;

        if status != SopRunStatus::PausedCheckpoint {
            bail!("Run {run_id} is not paused at a checkpoint (status: {status})");
        }

        if self.is_park_persist_pending(run_id) {
            bail!(
                "Run {run_id} cannot resolve: its parked checkpoint snapshot is not yet durably persisted (retrying)"
            );
        }

        let (_, sop) = self.resolve_active_run_sop(run_id)?;
        let current_step_number = self
            .active_runs
            .get(run_id)
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?
            .current_step;
        let current_step = self.resolve_sop_step(&sop, current_step_number)?;

        // Resolve a failure-route target before mutating the parked run. A stale
        // `Goto` must leave the checkpoint untouched and re-resolvable.
        if let super::step_contract::StepFailure::Goto { step } = &current_step.on_failure {
            self.resolve_sop_step(&sop, *step)?;
        }

        let prior_run = self
            .active_runs
            .get(run_id)
            .cloned()
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
        // Classify the denial's routing outcome BEFORE any mutation, using the
        // AUTHORITATIVE failure router (not a second copy of its logic). A denial
        // records the checkpoint step `Failed`; the router computes `retries_consumed`
        // as (Failed count - 1) after that record, so before it the current Failed
        // count for this step is exactly that value.
        let retries_consumed = self
            .active_runs
            .get(run_id)
            .map(|run| {
                run.step_results
                    .iter()
                    .filter(|r| {
                        r.step_number == current_step.number && r.status == SopStepStatus::Failed
                    })
                    .count() as u32
            })
            .unwrap_or(0);
        let terminates = matches!(
            route::failure::route_failure(
                &current_step.on_failure,
                retries_consumed,
                self.config.max_step_retries,
            ),
            NextStep::Fail(_)
        );
        if terminates {
            // TERMINAL denial (default `Fail`, or a `Retry` whose budget is spent):
            // it must reacquire to complete atomically even under saturation - gating
            // a run that is ENDING on a free slot would strand it. This is the
            // terminal-rollback atomicity path; it stays UNCAPPED by design.
            self.reacquire_claim_uncapped(run_id)?;
        } else {
            // CONTINUING denial (`Goto`, or a `Retry` with budget remaining): it
            // resumes execution, so it must pass the SAME capped store CAS every other
            // resume-to-continue path uses, honoring the per-SOP and global limits. At
            // capacity this returns `ResumeAtCapacity`; the `?` early-returns with the
            // checkpoint still parked and re-resolvable (no mutation, no retention
            // marker yet) - typed backpressure, never an over-cap execution.
            self.reacquire_claim_on_resume(run_id)?;
        }
        if let Err(marker_err) = self
            .store
            .mark_claim_retained_after_terminal_rollback(run_id)
        {
            self.active_runs.insert(run_id.to_string(), prior_run);
            self.release_claim_on_park(run_id);
            return Err(anyhow::Error::msg(format!(
                "failed to persist terminal-rollback claim retention marker for run {run_id}: {marker_err}"
            )));
        }
        self.claims_retained_after_terminal_rollback
            .insert(run_id.to_string());

        let detail = reason.unwrap_or_else(|| "checkpoint denied by operator".to_string());
        let now = now_iso8601();

        if let Some(run) = self.active_runs.get_mut(run_id) {
            run.status = SopRunStatus::Running;
            run.waiting_since = None;
        }
        match self.record_deterministic_step_result(
            run_id,
            &sop,
            &current_step,
            SopStepStatus::Failed,
            detail.clone(),
            serde_json::Value::String(detail.clone()),
            now.clone(),
            Some(now),
        ) {
            Ok(action) => {
                if !self.persist_active_checked(run_id) {
                    self.active_runs.insert(run_id.to_string(), prior_run);
                    self.claims_pending_persist.remove(run_id);
                    self.claims_retained_after_terminal_rollback.remove(run_id);
                    self.release_claim_on_park(run_id);
                    return Err(anyhow::Error::msg(format!(
                        "failed to persist checkpoint denial transition for run {run_id}"
                    )));
                }
                if self.active_runs.get(run_id).is_some_and(|run| {
                    matches!(
                        run.status,
                        SopRunStatus::WaitingApproval | SopRunStatus::PausedCheckpoint
                    )
                }) {
                    // The denial ROUTED to another gate and the new parked snapshot
                    // is durably persisted, so this run continued — it did NOT terminal-
                    // rollback. The reacquired claim still carries the durable terminal-
                    // rollback retention marker, which is now stale. Clear it with a
                    // CHECKED release: a swallowed failure would leave a live durable
                    // marker on a continued run, which `restore_runs` would then renew
                    // forever (the slot leak this PR exists to prevent). If the release
                    // fails we must NOT report success with a live marker — roll back to
                    // the pre-decision park, drop the in-memory retention/pending
                    // tracking (so the stale claim is not heartbeated and the lease
                    // reaper frees it), and surface the error so the caller retries.
                    if let Err(e) = self.release_claim_checked(run_id) {
                        self.active_runs.insert(run_id.to_string(), prior_run);
                        self.claims_pending_persist.remove(run_id);
                        self.claims_retained_after_terminal_rollback.remove(run_id);
                        return Err(anyhow::Error::msg(format!(
                            "failed to release exec claim after routing checkpoint denial for run {run_id}: {e}"
                        )));
                    }
                    self.claims_pending_persist.remove(run_id);
                }
                self.claims_retained_after_terminal_rollback.remove(run_id);
                self.record_transition_event(
                    run_id,
                    "checkpoint_denied",
                    Some(detail),
                    ::serde_json::json!({
                        "step": current_step.number,
                        "kind": current_step.kind.to_string(),
                    }),
                );
                Ok(action)
            }
            Err(e) => {
                self.restore_prior_run(run_id, prior_run, &e);
                // The terminal write was rejected, so the durable store may still
                // restore this parked run. Keep the claim acquired for this decision
                // attempt to prevent another trigger from taking its execution slot.
                Err(e)
            }
        }
    }

    /// Prepare a `WaitingApproval` gate clear: mutate the in-memory run to the
    /// target state and describe how the wrapper must commit it with the gate
    /// ledger row. The wrapper owns persistence and post-commit secondary events.
    ///
    /// All-or-nothing: the SOP definition and current step are resolved (and
    /// bounds-checked) BEFORE any in-memory mutation, so a definition removed or
    /// shrunk mid-run returns `Err` with the gate left untouched (still
    /// `WaitingApproval`, re-resolvable) rather than half-transitioned or panicking
    /// on an out-of-range step index (which would poison the engine mutex). The
    /// pure prefix of these lookups is exposed as `can_clear_waiting_gate` so
    /// `resolve_gate` can fail closed before it touches the claim or the ledger.
    fn clear_waiting_gate(&mut self, run_id: &str) -> Result<GateClearTransition> {
        let (sop_name, current_step) = {
            let run = self
                .active_runs
                .get(run_id)
                .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
            (run.sop_name.clone(), run.current_step)
        };

        let sop = self
            .sops
            .iter()
            .find(|s| s.name == sop_name)
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"sop_name": sop_name})),
                    "SOP engine: sop no longer loaded (definition removed mid-run)"
                );
                anyhow::Error::msg(format!("SOP '{sop_name}' no longer loaded"))
            })?
            .clone();

        // Resolve the waiting step by its NUMBER (not vec position): a routed SOP with
        // non-contiguous step numbers (e.g. 1, 5) means position != number, and a
        // positional lookup would resume the wrong step - and, worse, only AFTER
        // resolve_gate already reacquired the claim and wrote the gate_resolved row.
        let step = self.resolve_sop_step(&sop, current_step)?;

        let run_data = {
            let run = self
                .active_runs
                .get(run_id)
                .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
            RunData::from_step_results(&run.step_results)
        };
        if !route::eligible(&step, &run_data) {
            return self.gate_step_pending_transition(
                run_id,
                &sop,
                step.number,
                format!("step {} dependencies not satisfied", step.number),
            );
        }

        let input = {
            let run = self
                .active_runs
                .get(run_id)
                .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
            step_input_value(run, step.number)
        };
        if let Some(reason) = self.schema_input_failure_reason(&step, &input) {
            return self.gate_schema_failure_transition(run_id, step.number, "input", reason);
        }

        // The exec claim was already re-acquired by resolve_gate BEFORE the audit row
        // (so a claim failure never writes a false gate_resolved row, and the run
        // holds its claim before EITHER the Pending or the Running transition here).

        // The lookups succeeded; commit the transition.
        let run = self
            .active_runs
            .get_mut(run_id)
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
        run.status = SopRunStatus::Running;
        run.waiting_since = None;
        let context = format_step_context(&sop, run, &step, &self.config);

        Ok(GateClearTransition::Active {
            action: Box::new(execute_step_action(
                self.execution_capability.as_ref(),
                &sop,
                &step,
                run_id.to_string(),
                context,
            )),
            follow_up: None,
        })
    }

    /// List finished runs, optionally filtered by SOP name.
    pub fn finished_runs(&self, sop_name: Option<&str>) -> Vec<&SopRun> {
        self.finished_runs
            .iter()
            .filter(|r| sop_name.is_none_or(|name| r.sop_name == name))
            .collect()
    }

    /// Summaries of every run the engine currently holds: live runs from the
    /// active set plus retained terminal runs, newest first by start time.
    /// This is the enumeration the Runs surface polls; it never touches the
    /// durable store directly, so it reflects exactly what the running engine
    /// knows (active set + `max_finished_runs` retention window).
    pub fn run_summaries(&self, sop_name: Option<&str>) -> Vec<SopRunSummary> {
        let mut out: Vec<SopRunSummary> = self
            .active_runs
            .values()
            .filter(|r| sop_name.is_none_or(|name| r.sop_name == name))
            .map(|r| SopRunSummary::from_run(r, true))
            .chain(
                self.finished_runs
                    .iter()
                    .filter(|r| sop_name.is_none_or(|name| r.sop_name == name))
                    .map(|r| SopRunSummary::from_run(r, false)),
            )
            .collect();
        out.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        out
    }

    /// Return cumulative deterministic execution savings.
    pub fn deterministic_savings(&self) -> &DeterministicSavings {
        &self.deterministic_savings
    }

    /// Save a procedural-memory proposal into the shared SOP store. This is the
    /// production-facing engine surface for proposal approval/write-back.
    pub fn save_proposal(&self, proposal: &ProposalRecord) -> Result<(), StoreError> {
        self.store.save_proposal(proposal)
    }

    /// Load a procedural-memory proposal by id from the shared SOP store.
    pub fn load_proposal(&self, id: &str) -> Result<Option<ProposalRecord>, StoreError> {
        self.store.load_proposal(id)
    }

    /// List procedural-memory proposals, optionally filtered by lifecycle status.
    pub fn list_proposals(
        &self,
        status: Option<ProposalStatus>,
    ) -> Result<Vec<ProposalRecord>, StoreError> {
        self.store.list_proposals(status)
    }

    // ── Deterministic execution ─────────────────────────────────

    /// Start a deterministic SOP run. Steps execute sequentially without LLM
    /// round-trips. Returns the first action (DeterministicStep or CheckpointWait).
    pub fn start_deterministic_run(
        &mut self,
        sop_name: &str,
        event: SopEvent,
    ) -> Result<SopRunAction> {
        // A2: this is a PUBLIC start entrypoint, so it must enforce the admission
        // policy itself - a direct caller must not be able to bypass Hold / Coalesce
        // / the pending-approval pool that `start_run` enforces. (When reached via
        // `start_run` the re-check is idempotent under the same held lock.)
        self.enforce_admission(sop_name)?;

        let sop = self.get_sop(sop_name).ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"sop_name": sop_name})),
                "SOP engine: sop not found"
            );
            anyhow::Error::msg(format!("SOP not found: {sop_name}"))
        })?;

        // Reject a non-deterministic SOP BEFORE reserving a slot, so a wrong-mode direct
        // call cannot claim (and then have to roll back) an execution slot.
        if sop.execution_mode != SopExecutionMode::Deterministic {
            bail!(
                "SOP '{}' is not in deterministic mode (mode: {})",
                sop_name,
                sop.execution_mode
            );
        }

        // Reserve + activate through the shared two-phase start path (identical run_id
        // prefix, logging, and dispatch to the pre-refactor inline body).
        let reservation = self.reserve_run_slot(sop_name)?;
        self.activate_reserved_run(reservation, event, None, None)
    }

    pub fn drive_headless_deterministic(
        &mut self,
        run_id: &str,
        first_action: SopRunAction,
    ) -> Result<SopRunAction> {
        let mut action = first_action;
        loop {
            action = self.advance_headless_deterministic_step(run_id, action)?;
            if !matches!(action, SopRunAction::DeterministicStep { .. }) {
                return Ok(action);
            }
        }
    }

    /// Preserve the synchronous checkpoint contract for built-in capability
    /// tails without consuming an `Execute` action that belongs to an external
    /// agent driver.
    fn drive_inline_capability_tail(
        &mut self,
        run_id: &str,
        action: SopRunAction,
    ) -> Result<SopRunAction> {
        if matches!(
            action,
            SopRunAction::DeterministicStep {
                ref step,
                ..
            } if step.kind == SopStepKind::Capability
        ) {
            self.drive_headless_deterministic(run_id, action)
        } else {
            Ok(action)
        }
    }

    /// Execute at most one deterministic capability step. Async drivers call
    /// this once per engine-lock acquisition so an operator cancellation can
    /// acquire the lock and become visible before the next step dispatches.
    pub fn advance_headless_deterministic_step(
        &mut self,
        run_id: &str,
        action: SopRunAction,
    ) -> Result<SopRunAction> {
        if let Some(stop) = self.before_driver_step(run_id)? {
            return Ok(stop);
        }
        let advanced = match action {
            SopRunAction::DeterministicStep {
                ref step,
                ref input,
                ..
            } if step.kind == SopStepKind::Capability => {
                let (_, sop) = self.resolve_active_run_sop(run_id)?;
                self.execute_capability_step(&sop, run_id, step, input.clone())
            }
            SopRunAction::DeterministicStep {
                ref step,
                ref run_id,
                ..
            } => {
                let sop_name = self
                    .active_runs
                    .get(run_id)
                    .map(|run| run.sop_name.clone())
                    .unwrap_or_default();
                self.fail_headless_driverless_step(run_id, &sop_name, step)
            }
            terminal => Ok(terminal),
        };
        self.finish_control_after_refused_write(run_id, advanced)
    }

    /// Finalize an exhausted headless run, giving an accepted cancellation
    /// precedence over the budget failure.
    pub(crate) fn fail_headless_step_budget(&mut self, run_id: &str) -> Result<SopRunAction> {
        if let Some(cancelled) = self.finish_requested_cancellation(run_id)? {
            return Ok(cancelled);
        }
        self.step_budget_finalization_ready
            .insert(run_id.to_string());
        let result = self.finish_run(
            run_id,
            SopRunStatus::Failed,
            Some("SOP headless driver step budget exhausted".to_string()),
        );
        self.finish_control_after_refused_write(run_id, result)
    }

    /// Advance a deterministic run with the output of the current step.
    /// The output is piped as input to the next step.
    pub fn advance_deterministic_step(
        &mut self,
        run_id: &str,
        step_output: serde_json::Value,
        step_timestamps: Option<(String, Option<String>)>,
    ) -> Result<SopRunAction> {
        if self
            .active_runs
            .get(run_id)
            .is_some_and(|run| run.status == SopRunStatus::PausedByOperator)
        {
            bail!("Run {run_id} is paused by the operator");
        }
        let (_, sop) = self.resolve_active_run_sop(run_id)?;
        let current_step_number = self
            .active_runs
            .get(run_id)
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?
            .current_step;
        let current_step = self.resolve_sop_step(&sop, current_step_number)?;
        let (started_at, completed_at) = match step_timestamps {
            Some((started, completed)) => (started, completed),
            None => {
                let run = self
                    .active_runs
                    .get(run_id)
                    .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
                (run.started_at.clone(), Some(now_iso8601()))
            }
        };

        self.record_deterministic_step_result(
            run_id,
            &sop,
            &current_step,
            SopStepStatus::Completed,
            step_output.to_string(),
            step_output,
            started_at,
            completed_at,
        )
    }

    fn forge_comment_authorized_by_prior_checkpoint(
        &self,
        sop: &Sop,
        run_id: &str,
        step_number: u32,
        input: &serde_json::Value,
    ) -> bool {
        let Some(run) = self.active_runs.get(run_id) else {
            return false;
        };
        let checkpoint_revision = run.revision;
        let Some(checkpoint_result) = run
            .step_results
            .iter()
            .rev()
            .find(|result| result.status == SopStepStatus::Completed)
        else {
            return false;
        };
        let checkpoint_step_number = checkpoint_result.step_number;
        if !sop.steps.iter().any(|step| {
            step.number == checkpoint_step_number && step.kind == SopStepKind::Checkpoint
        }) {
            return false;
        }
        if checkpoint_step_number >= step_number {
            return false;
        }
        if !forge_comment_input_matches_checkpoint_output(input, checkpoint_result) {
            return false;
        }

        self.run_events(run_id).is_ok_and(|events| {
            events.iter().any(|event| {
                event.kind.as_str() == "gate_resolved"
                    && event.payload.get("step").and_then(|value| value.as_u64())
                        == Some(u64::from(checkpoint_step_number))
                    && event
                        .payload
                        .get("checkpoint_revision")
                        .and_then(|value| value.as_u64())
                        == Some(u64::from(checkpoint_revision))
                    && event
                        .payload
                        .get("source")
                        .and_then(|value| value.as_str())
                        .is_some_and(|source| source != "agent" && source != "system")
                    && matches!(
                        event
                            .payload
                            .get("decision")
                            .and_then(|value| value.as_str()),
                        Some("approve") | Some("amend")
                    )
            })
        })
    }

    fn forge_comment_effect_payload(
        &self,
        sop: &Sop,
        step_number: u32,
        input: &Value,
    ) -> Result<Value> {
        let target =
            super::capability::resolve_forge_comment_target(input).map_err(anyhow::Error::msg)?;
        Ok(::serde_json::json!({
            "capability": "forge.comment",
            "sop_name": sop.name,
            "step": step_number,
            "channel": target.channel,
            "repo": target.repo,
            "number": target.number,
            "body": target.body,
        }))
    }

    fn forge_comment_success_output(&self, input: &Value) -> Result<Value> {
        let target =
            super::capability::resolve_forge_comment_target(input).map_err(anyhow::Error::msg)?;
        Ok(::serde_json::json!({
            "posted": true,
            "repo": target.repo,
            "number": target.number,
        }))
    }

    fn forge_comment_effect_state(
        &self,
        run_id: &str,
        effect_payload: &Value,
    ) -> Result<(bool, bool), StoreError> {
        let mut started = false;
        let mut completed = false;
        for event in self.store.list_events(run_id)? {
            if event.payload == *effect_payload {
                match event.kind.as_str() {
                    "capability_effect_started" => started = true,
                    "capability_effect_completed" => completed = true,
                    _ => {}
                }
            }
        }
        Ok((started, completed))
    }

    fn record_forge_comment_effect_marker(
        &self,
        run_id: &str,
        kind: &str,
        effect_payload: Value,
    ) -> Result<(), StoreError> {
        self.store
            .append_event(&SopEventRecord {
                run_id: run_id.to_string(),
                seq: 0,
                ts: now_iso8601(),
                kind: kind.to_string(),
                actor: None,
                reason: None,
                payload: effect_payload,
            })
            .map(|_| ())
    }

    fn record_forge_comment_failure(
        &mut self,
        run_id: &str,
        sop: &Sop,
        step: &SopStep,
        error: String,
        started_at: String,
    ) -> Result<SopRunAction> {
        self.metrics.record_capability_executed(&sop.name);
        let completed_at = Some(now_iso8601());
        self.record_deterministic_step_result(
            run_id,
            sop,
            step,
            SopStepStatus::Failed,
            error.clone(),
            serde_json::Value::String(error),
            started_at,
            completed_at,
        )
    }

    fn execute_forge_comment_step(
        &mut self,
        sop: &Sop,
        run_id: &str,
        step: &SopStep,
        input: Value,
        capability_input: Value,
        started_at: String,
    ) -> Result<SopRunAction> {
        if !self.forge_comment_authorized_by_prior_checkpoint(
            sop,
            run_id,
            step.number,
            &capability_input,
        ) {
            return self.record_forge_comment_failure(
                run_id,
                sop,
                step,
                "forge.comment requires the immediately preceding checkpoint to approve the exact repo, number, body, and channel"
                    .to_string(),
                started_at,
            );
        }

        let effect_payload =
            match self.forge_comment_effect_payload(sop, step.number, &capability_input) {
                Ok(payload) => payload,
                Err(e) => {
                    return self.record_forge_comment_failure(
                        run_id,
                        sop,
                        step,
                        format!("forge.comment: invalid target for effect ledger: {e}"),
                        started_at,
                    );
                }
            };
        let success_output = match self.forge_comment_success_output(&capability_input) {
            Ok(output) => output,
            Err(e) => {
                return self.record_forge_comment_failure(
                    run_id,
                    sop,
                    step,
                    format!("forge.comment: invalid target for success replay: {e}"),
                    started_at,
                );
            }
        };

        match self.forge_comment_effect_state(run_id, &effect_payload) {
            Ok((_started, true)) => {
                self.metrics.record_capability_executed(&sop.name);
                let completed_at = Some(now_iso8601());
                return self.record_deterministic_step_result(
                    run_id,
                    sop,
                    step,
                    SopStepStatus::Completed,
                    success_output.to_string(),
                    success_output,
                    started_at,
                    completed_at,
                );
            }
            Ok((true, false)) => {
                return self.record_forge_comment_failure(
                    run_id,
                    sop,
                    step,
                    "forge.comment has a prior unconfirmed public-send attempt for this run/step/target; refusing to replay automatically"
                        .to_string(),
                    started_at,
                );
            }
            Ok((false, false)) => {}
            Err(e) => {
                return self.record_forge_comment_failure(
                    run_id,
                    sop,
                    step,
                    format!(
                        "forge.comment cannot inspect durable effect ledger (fail-closed): {e}"
                    ),
                    started_at,
                );
            }
        }

        if let Err(e) = self.record_forge_comment_effect_marker(
            run_id,
            "capability_effect_started",
            effect_payload.clone(),
        ) {
            return self.record_forge_comment_failure(
                run_id,
                sop,
                step,
                format!(
                    "forge.comment cannot persist public-send attempt marker (fail-closed): {e}"
                ),
                started_at,
            );
        }

        let ctx = super::capability::CapabilityContext {
            run_id: run_id.to_string(),
            sop_name: sop.name.clone(),
            step_number: step.number,
            sop_location: sop.location.clone(),
        };
        let result = self.capabilities.execute_step(ctx, step, input);
        self.metrics.record_capability_executed(&sop.name);
        let completed_at = Some(now_iso8601());
        match result {
            Ok(result) if result.success => {
                if let Err(e) = self.record_forge_comment_effect_marker(
                    run_id,
                    "capability_effect_completed",
                    effect_payload,
                ) {
                    let error = format!(
                        "forge.comment posted but could not persist success marker (fail-closed; refusing replay): {e}"
                    );
                    return self.record_deterministic_step_result(
                        run_id,
                        sop,
                        step,
                        SopStepStatus::Failed,
                        error.clone(),
                        serde_json::Value::String(error),
                        started_at,
                        completed_at,
                    );
                }
                self.record_deterministic_step_result(
                    run_id,
                    sop,
                    step,
                    SopStepStatus::Completed,
                    result.output.to_string(),
                    result.output,
                    started_at,
                    completed_at,
                )
            }
            Ok(result) => {
                let error = result
                    .error
                    .unwrap_or_else(|| "capability returned failure".to_string());
                self.record_deterministic_step_result(
                    run_id,
                    sop,
                    step,
                    SopStepStatus::Failed,
                    error.clone(),
                    serde_json::Value::String(error),
                    started_at,
                    completed_at,
                )
            }
            Err(e) => {
                let error = e.to_string();
                self.record_deterministic_step_result(
                    run_id,
                    sop,
                    step,
                    SopStepStatus::Failed,
                    error.clone(),
                    serde_json::Value::String(error),
                    started_at,
                    completed_at,
                )
            }
        }
    }

    fn execute_capability_step(
        &mut self,
        sop: &Sop,
        run_id: &str,
        step: &SopStep,
        input: serde_json::Value,
    ) -> Result<SopRunAction> {
        let started_at = now_iso8601();
        let capability_input = step.capability_call_input(input.clone());
        if step.capability_id() == Some("forge.comment") {
            return self.execute_forge_comment_step(
                sop,
                run_id,
                step,
                input,
                capability_input,
                started_at,
            );
        }

        let ctx = super::capability::CapabilityContext {
            run_id: run_id.to_string(),
            sop_name: sop.name.clone(),
            step_number: step.number,
            sop_location: sop.location.clone(),
        };
        let result = self.capabilities.execute_step(ctx, step, input);
        self.metrics.record_capability_executed(&sop.name);
        let completed_at = Some(now_iso8601());
        match result {
            Ok(result) if result.success => self.record_deterministic_step_result(
                run_id,
                sop,
                step,
                SopStepStatus::Completed,
                result.output.to_string(),
                result.output,
                started_at,
                completed_at,
            ),
            Ok(result) => {
                let error = result
                    .error
                    .unwrap_or_else(|| "capability returned failure".to_string());
                self.record_deterministic_step_result(
                    run_id,
                    sop,
                    step,
                    SopStepStatus::Failed,
                    error.clone(),
                    serde_json::Value::String(error),
                    started_at,
                    completed_at,
                )
            }
            Err(e) => {
                let error = e.to_string();
                self.record_deterministic_step_result(
                    run_id,
                    sop,
                    step,
                    SopStepStatus::Failed,
                    error.clone(),
                    serde_json::Value::String(error),
                    started_at,
                    completed_at,
                )
            }
        }
    }

    fn record_deterministic_step_result(
        &mut self,
        run_id: &str,
        sop: &Sop,
        current_step: &SopStep,
        status: SopStepStatus,
        recorded_output: String,
        routed_output: serde_json::Value,
        started_at: String,
        completed_at: Option<String>,
    ) -> Result<SopRunAction> {
        let run = self.active_runs.get_mut(run_id).ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"run_id": run_id})),
                "SOP engine: active run not found"
            );
            anyhow::Error::msg(format!("Active run not found: {run_id}"))
        })?;
        let retry_input = retry_input_value(run, current_step.number);
        run.step_results.push(SopStepResult {
            step_number: run.current_step,
            status,
            output: recorded_output,
            started_at,
            completed_at,
            effective_agent: None,
            tool_calls: Vec::new(),
        });

        let mut last_status = status;
        if status == SopStepStatus::Completed {
            if let Err(reason) = self.validate_step_output(current_step, &routed_output) {
                last_status = SopStepStatus::Failed;
                let full_reason = format!(
                    "Step {} output schema validation failed: {reason}",
                    current_step.number
                );
                self.record_transition_event(
                    run_id,
                    "step_schema_reject",
                    Some(full_reason.clone()),
                    ::serde_json::json!({
                        "step": current_step.number,
                        "phase": "output",
                    }),
                );
                if let Some(recorded) = self
                    .active_runs
                    .get_mut(run_id)
                    .and_then(|run| run.step_results.last_mut())
                {
                    recorded.status = SopStepStatus::Failed;
                    recorded.output = full_reason;
                }
            } else if let Some(run) = self.active_runs.get_mut(run_id) {
                run.llm_calls_saved += 1;
            }
        }

        self.route_recorded_step(
            run_id,
            sop,
            current_step,
            last_status,
            true,
            Some(retry_input),
            Some(routed_output),
        )
    }

    fn resolve_active_run_sop(&self, run_id: &str) -> Result<(String, Sop)> {
        let sop_name = self
            .active_runs
            .get(run_id)
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?
            .sop_name
            .clone();
        let sop = self
            .sops
            .iter()
            .find(|s| s.name == sop_name)
            .cloned()
            .ok_or_else(|| anyhow::Error::msg(format!("SOP '{sop_name}' no longer loaded")))?;
        Ok((sop_name, sop))
    }

    fn fail_headless_driverless_step(
        &mut self,
        run_id: &str,
        sop_name: &str,
        step: &SopStep,
    ) -> Result<SopRunAction> {
        let reason = format!(
            "Headless deterministic SOP step {} '{}' requires an external driver; it was not executed",
            step.number, step.title
        );
        let now = now_iso8601();
        if let Some(run) = self.active_runs.get_mut(run_id) {
            run.step_results.push(SopStepResult {
                step_number: step.number,
                status: SopStepStatus::Failed,
                output: reason.clone(),
                started_at: now.clone(),
                completed_at: Some(now),
                effective_agent: None,
                tool_calls: Vec::new(),
            });
        }
        self.record_transition_event(
            run_id,
            "headless_driver_missing",
            Some(reason.clone()),
            ::serde_json::json!({
                "sop_name": sop_name,
                "step": step.number,
                "kind": step.kind.to_string(),
            }),
        );
        self.finish_run(run_id, SopRunStatus::Failed, Some(reason))
    }

    /// Resume a deterministic run from persisted state.
    pub fn resume_deterministic_run(
        &mut self,
        state: DeterministicRunState,
    ) -> Result<SopRunAction> {
        self.refuse_stale_gate_copy(&state.run_id)?;
        // Validate the run exists and is paused (immutable read), capturing its SOP
        // name, before any mutation - so the fail-closed reacquire can run first.
        let sop_name = match self.active_runs.get(&state.run_id) {
            Some(run) if run.status == SopRunStatus::PausedCheckpoint => run.sop_name.clone(),
            Some(run) => {
                bail!(
                    "Run {} is not paused at checkpoint (status: {})",
                    state.run_id,
                    run.status
                );
            }
            None => {
                let run_id = state.run_id.clone();
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"run_id": run_id})),
                    "SOP engine: active run not found"
                );
                bail!("Active run not found: {}", state.run_id);
            }
        };

        // Refuse to resume while the checkpoint's parked snapshot has not yet
        // been durably persisted (see `is_park_persist_pending`'s doc): the kept
        // claim predates this attempt, and reacquiring on top of it would give a
        // later rollback or a maintenance retry no way to distinguish "freshly
        // reacquired" from "pre-existing, must survive."
        if self.is_park_persist_pending(&state.run_id) {
            bail!(
                "Run {} cannot resume: its parked checkpoint snapshot is not yet durably persisted (retrying)",
                state.run_id
            );
        }

        let sop = self
            .sops
            .iter()
            .find(|s| s.name == sop_name)
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"sop_name": sop_name.as_str()})),
                    "SOP engine: sop no longer loaded (definition removed mid-run)"
                );
                anyhow::Error::msg(format!("SOP '{sop_name}' no longer loaded"))
            })?
            .clone();

        // Pre-flight the step this resume will advance to BEFORE reacquiring the
        // claim or mutating the run: a definition shrunk while parked must fail
        // closed here, with the run left untouched at `PausedCheckpoint`
        // (re-resolvable), instead of after the mutation below - which would
        // otherwise strand the run in `Running`, holding a claim, with no way to
        // make progress.
        let resume_step = if state.last_completed_step == 0 {
            1
        } else {
            state.last_completed_step
        };
        self.resolve_sop_step(&sop, resume_step)?;

        // A1: fail-closed - a restored parked run holds no exec claim; re-acquire it
        // BEFORE the transition and abort (leaving the run paused) if it fails.
        self.reacquire_claim_on_resume(&state.run_id)?;

        let run = self
            .active_runs
            .get_mut(&state.run_id)
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {}", state.run_id)))?;
        let prior_waiting_since = run.waiting_since.clone();
        let prior_llm_calls_saved = run.llm_calls_saved;
        let prior_current_step = run.current_step;
        run.status = SopRunStatus::Running;
        run.waiting_since = None;
        run.llm_calls_saved = state.llm_calls_saved;
        // Resuming past step 0 re-enters at the last completed step. Set it
        // here, under the lookup that just validated the run, so the dispatch
        // below never needs a second, fallible lookup of the same run.
        if state.last_completed_step != 0 {
            run.current_step = state.last_completed_step;
        }
        for (step_number, output) in &state.step_outputs {
            let already_recorded = run
                .step_results
                .iter()
                .any(|result| result.step_number == *step_number);
            if !already_recorded {
                run.step_results.push(SopStepResult {
                    step_number: *step_number,
                    status: SopStepStatus::Completed,
                    output: output.to_string(),
                    started_at: state.persisted_at.clone(),
                    completed_at: Some(state.persisted_at.clone()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                });
            }
        }

        let last_output = state
            .step_outputs
            .get(&state.last_completed_step)
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let run_id = state.run_id.clone();

        let outcome = if state.last_completed_step == 0 {
            self.dispatch_deterministic_step(&run_id, &sop, 1, last_output)
        } else {
            self.resolve_sop_step(&sop, state.last_completed_step)
                .and_then(|current_step| {
                    self.route_recorded_step(
                        &run_id,
                        &sop,
                        &current_step,
                        SopStepStatus::Completed,
                        true,
                        None,
                        Some(last_output),
                    )
                })
        };

        match outcome {
            Ok(action) => Ok(action),
            Err(e) => {
                // Defensive: the pre-flight above validated the same step lookup
                // under this lock, so this is unreachable in practice. If it still
                // fails, roll the run back to `PausedCheckpoint` and release the
                // just-reacquired claim so it doesn't get stuck in `Running`
                // holding a leaked exec slot. A stale copy has already adopted
                // the stored record; leave that in place.
                if !err_is_stale_run_copy(&e)
                    && let Some(run) = self.active_runs.get_mut(&run_id)
                {
                    run.status = SopRunStatus::PausedCheckpoint;
                    run.waiting_since = prior_waiting_since;
                    run.llm_calls_saved = prior_llm_calls_saved;
                    run.current_step = prior_current_step;
                }
                self.release_claim_on_park(&run_id);
                Err(e)
            }
        }
    }

    /// Resolve the action for a deterministic step (execute or checkpoint).
    fn resolve_deterministic_action(
        &mut self,
        sop: &Sop,
        run_id: &str,
        step: &SopStep,
        input: serde_json::Value,
    ) -> Result<SopRunAction> {
        let run_data = {
            let run = self
                .active_runs
                .get(run_id)
                .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
            RunData::from_step_results(&run.step_results)
        };
        if !route::eligible(step, &run_data) {
            return Ok(self.mark_step_pending(
                run_id,
                sop,
                step.number,
                format!("step {} dependencies not satisfied", step.number),
            ));
        }

        if let Some(action) = self.schema_input_failure_action(run_id, step, &input)? {
            return Ok(action);
        }

        match step.kind {
            SopStepKind::Checkpoint => {
                if let Some(reason) = self.pending_pool_full_reason(sop) {
                    Self::log_pending_capacity_full(run_id, &reason);
                    return Ok(self.mark_step_pending(run_id, sop, step.number, reason));
                }

                // Persist the checkpoint state before flipping the run status. If
                // the state-file write fails, the run remains Running with its
                // execution claim still heartbeat-eligible.
                let state_file = self.persist_deterministic_state(run_id, sop, true)?;

                // A prior checkpoint's recorded result (it records on resolve)
                // means this run has presented a gate before.
                let has_prior_gate = self.active_runs.get(run_id).is_some_and(|run| {
                    run.step_results.iter().any(|r| {
                        sop.steps
                            .iter()
                            .any(|s| s.number == r.step_number && s.kind == SopStepKind::Checkpoint)
                    })
                });
                // Pause at checkpoint - persist state and wait for approval
                if let Some(run) = self.active_runs.get_mut(run_id) {
                    run.status = SopRunStatus::PausedCheckpoint;
                    run.waiting_since = Some(now_iso8601());
                    // A NEW gate presentation (not a revise re-park): after the
                    // run's first-ever park, bump the presentation counter so
                    // this gate's prompt reference can never collide with an
                    // earlier gate's leftover buttons, and rebase the per-gate
                    // revise budget (`revision - revision_base`).
                    if run.revision > 0 || has_prior_gate {
                        run.revision += 1;
                    }
                    run.revision_base = run.revision;
                }

                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                    &format!(
                        "Deterministic SOP run {run_id}: checkpoint at step {} '{}', state persisted to {}",
                        step.number,
                        step.title,
                        state_file.display().to_string()
                    )
                );

                // Mirror the paused checkpoint into the shared run store (alongside
                // the deterministic state file) so a restart leaves a non-terminal
                // row for restore_runs() to rehydrate. A1: free the exec slot while
                // the run waits at the checkpoint - but only AFTER the parked
                // snapshot is durably persisted (else keep the claim).
                match self.persist_parked_snapshot_then_release_claim(run_id) {
                    // A policy-gated checkpoint is the same durable approval boundary
                    // as `WaitingApproval`: send its configured request notice only
                    // after the parked snapshot is recoverable. If this write failed,
                    // the maintenance retry owns the eventual single notification.
                    ParkPersistOutcome::Released => self.notify_park_request(run_id),
                    ParkPersistOutcome::CapacityFull => {
                        let reason = self.pending_pool_capacity_raced_reason(sop);
                        Self::log_pending_capacity_full(run_id, &reason);
                        return Ok(self.mark_step_pending(run_id, sop, step.number, reason));
                    }
                    ParkPersistOutcome::PersistFailed => {
                        let reason =
                            format!("SOP '{}' park snapshot not yet durably persisted", sop.name);
                        return Ok(SopRunAction::Pending {
                            run_id: run_id.to_string(),
                            sop_name: sop.name.clone(),
                            step: step.number,
                            reason,
                        });
                    }
                    ParkPersistOutcome::Stale => return Err(self.drop_and_refuse(run_id)),
                }

                Ok(SopRunAction::CheckpointWait {
                    run_id: run_id.to_string(),
                    step: step.clone(),
                    state_file,
                })
            }
            SopStepKind::Capability | SopStepKind::Execute => {
                // Persist the active (Running) deterministic run so a restart mid-run
                // leaves a non-terminal row for restore_runs() to rehydrate. This is
                // the single sink for start / advance / resume deterministic steps.
                //
                // Capability execution is deliberately returned as an action instead
                // of running inline. Shared-engine drivers can then drop the lock
                // between capabilities, allowing cancellation to become visible at
                // the next safe step boundary.
                if let Some(parked) = self.park_if_requested(run_id)? {
                    return Ok(parked);
                }
                self.persist_active_before_dispatch(run_id)?;

                Ok(SopRunAction::DeterministicStep {
                    run_id: run_id.to_string(),
                    step: step.clone(),
                    input,
                })
            }
        }
    }

    /// Persist the current deterministic run state to a JSON file.
    fn persist_deterministic_state(
        &self,
        run_id: &str,
        sop: &Sop,
        paused_at_checkpoint: bool,
    ) -> Result<PathBuf> {
        let run = self.active_runs.get(run_id).ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"run_id": run_id})),
                "SOP engine: run not found in history"
            );
            anyhow::Error::msg(format!("Run not found: {run_id}"))
        })?;

        let mut step_outputs = HashMap::new();
        let mut last_completed_step = 0;
        for result in &run.step_results {
            if result.status == SopStepStatus::Completed {
                let value = jsonish_value(&result.output);
                step_outputs.insert(result.step_number, value);
                last_completed_step = result.step_number;
            }
        }

        let state = DeterministicRunState {
            run_id: run_id.to_string(),
            sop_name: run.sop_name.clone(),
            last_completed_step,
            total_steps: run.total_steps,
            step_outputs,
            persisted_at: now_iso8601(),
            llm_calls_saved: run.llm_calls_saved,
            paused_at_checkpoint,
        };

        // Write to SOP location directory, or system temp dir
        let temp_dir = std::env::temp_dir();
        let dir = sop.location.as_deref().unwrap_or(temp_dir.as_path());
        let state_file = dir.join(format!("{run_id}.state.json"));
        let json = serde_json::to_string_pretty(&state)?;
        std::fs::write(&state_file, json)?;

        Ok(state_file)
    }

    /// Best-effort removal of a run's park-snapshot file once the run is
    /// terminal. Mirrors `persist_deterministic_state`'s path resolution; a
    /// missing file (the run never parked) is not an error.
    fn remove_deterministic_state_file(&self, run: &SopRun) {
        let temp_dir = std::env::temp_dir();
        let dir = self
            .get_sop(&run.sop_name)
            .and_then(|sop| sop.location.clone())
            .unwrap_or(temp_dir);
        let path = dir.join(format!("{}.state.json", run.run_id));
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "run_id": run.run_id,
                            "path": path.display().to_string(),
                            "error": e.to_string(),
                        })),
                    "SOP engine: terminal run's park snapshot could not be removed"
                );
            }
        }
    }

    /// Load a persisted deterministic run state from a JSON file.
    pub fn load_deterministic_state(path: &Path) -> Result<DeterministicRunState> {
        let content = std::fs::read_to_string(path)?;
        let state: DeterministicRunState = serde_json::from_str(&content)?;
        Ok(state)
    }

    // ── Approval timeout ──────────────────────────────────────────

    pub fn check_approval_timeouts(&mut self) -> Vec<SopRunAction> {
        let action_cfg = self.config.approval_timeout_action;
        let mut actions = Vec::new();
        for run_id in self.overdue_waiting_run_ids() {
            // A gate another writer already resolved or moved on must not time
            // out here. Adopting the stored record drops it from this sweep;
            // nothing was attempted, so no refusal is recorded.
            if !matches!(self.adopt_if_stale(&run_id), Ok(None)) {
                continue;
            }
            if let Some(a) =
                super::approval::timeout::apply_timeout_action(self, &run_id, action_cfg)
            {
                actions.push(a);
            }
        }
        actions
    }

    fn overdue_waiting_run_ids(&self) -> Vec<String> {
        let timeout_secs = self.config.approval_timeout_secs;
        if timeout_secs == 0 {
            return Vec::new();
        }
        // cooldown_elapsed(ts, secs) returns true when (now - ts) >= secs.
        self.active_runs
            .values()
            .filter(|r| r.status == SopRunStatus::WaitingApproval)
            .filter(|r| !self.is_park_persist_pending(&r.run_id))
            .filter(|r| !self.activation_rollback_pending(&r.run_id))
            .filter(|r| {
                r.waiting_since
                    .as_deref()
                    .is_some_and(|ts| cooldown_elapsed(ts, timeout_secs))
            })
            .map(|r| r.run_id.clone())
            .collect()
    }

    pub fn run_maintenance_tick(&mut self) -> MaintenanceSummary {
        // Count overdue gates BEFORE applying the action: the fail-closed Escalate
        // default re-stamps in place and produces no action, so counting actions
        // alone would under-report the escalations.
        let timed_out = self.overdue_waiting_run_ids().len();
        let timeout_actions = self.check_approval_timeouts();
        self.retry_pending_park_persists();
        self.retry_capacity_blocked_gated_pends();
        let (finalized_step_budget_failures, cancelled_during_budget_retry) =
            self.retry_ready_step_budget_finalizations();
        let finalized_cancellations =
            cancelled_during_budget_retry + self.retry_ready_cancellation_finalizations();
        // Before the heartbeat, so a run that settles this pass releases its
        // claim instead of having it renewed once more.
        let settled_orphaned_runs = self.retry_pending_orphan_settlements();
        self.check_restored_pauses();
        self.heartbeat_active_claims();
        let reaped_claims = self.reap_expired_claims();
        let pruned_runs = self.prune_terminal_runs();
        MaintenanceSummary {
            timed_out,
            reaped_claims,
            pruned_runs,
            finalized_cancellations,
            finalized_step_budget_failures,
            settled_orphaned_runs,
            timeout_actions,
        }
    }

    /// Before a maintenance retry of a terminal write, adopt the stored record
    /// if another writer moved the run on; otherwise the refused write would be
    /// retried every tick. The driver for the run has already exited, so an
    /// adopted cancellation request is still safe to finish here. Returns
    /// whether the retry should go ahead this tick.
    fn adopt_stale_copy_for_retry(&mut self, run_id: &str) -> bool {
        match self.adopt_if_stale(run_id) {
            Ok(None) => true,
            Ok(Some(mut stale)) => {
                self.restore_finished_step_for_cancel(run_id, &mut stale);
                let _ = self.refused(stale);
                let cancel_requested = self
                    .active_runs
                    .get(run_id)
                    .is_some_and(|run| run.status == SopRunStatus::CancelRequested);
                if cancel_requested {
                    self.cancellation_finalization_ready
                        .insert(run_id.to_string());
                }
                false
            }
            // The store could not be read; try again next tick.
            Err(_) => false,
        }
    }

    fn retry_ready_step_budget_finalizations(&mut self) -> (usize, usize) {
        let ready: Vec<String> = self
            .step_budget_finalization_ready
            .iter()
            .cloned()
            .collect();
        let mut failed = 0;
        let mut cancelled = 0;
        for run_id in ready {
            if !self.adopt_stale_copy_for_retry(&run_id) {
                continue;
            }
            match self.active_runs.get(&run_id).map(|run| run.status) {
                Some(SopRunStatus::Running | SopRunStatus::PauseRequested) => {
                    match self.fail_headless_step_budget(&run_id) {
                        Ok(SopRunAction::Cancelled { .. }) => cancelled += 1,
                        Ok(_) => failed += 1,
                        Err(error) => {
                            ::zeroclaw_log::record!(
                                WARN,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Fail
                                )
                                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                                .with_attrs(::serde_json::json!({
                                    "run_id": run_id,
                                    "error": error.to_string(),
                                })),
                                "SOP maintenance: step-budget finalization retry failed"
                            );
                        }
                    }
                }
                Some(SopRunStatus::CancelRequested) => {
                    // A durable operator request supersedes the pending failure.
                    // The same driver-exited proof now makes cancellation safe
                    // to finalize during this maintenance pass.
                    self.step_budget_finalization_ready.remove(&run_id);
                    self.cancellation_finalization_ready.insert(run_id);
                }
                Some(_) | None => {
                    self.step_budget_finalization_ready.remove(&run_id);
                }
            }
        }
        (failed, cancelled)
    }

    fn retry_ready_cancellation_finalizations(&mut self) -> usize {
        let ready: Vec<String> = self
            .cancellation_finalization_ready
            .iter()
            .cloned()
            .collect();
        let mut finalized = 0;
        for run_id in ready {
            if !self.adopt_stale_copy_for_retry(&run_id) {
                continue;
            }
            match self.finish_requested_cancellation(&run_id) {
                Ok(Some(_)) => finalized += 1,
                Ok(None) => {
                    self.cancellation_finalization_ready.remove(&run_id);
                }
                Err(error) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "run_id": run_id,
                                "error": error.to_string(),
                            })),
                        "SOP maintenance: cancellation finalization retry failed"
                    );
                }
            }
        }
        finalized
    }

    /// Reclaim concurrency-claim leases past their expiry (the holder died without
    /// releasing). Best-effort: a store error is logged and the pass continues.
    /// Returns the number reclaimed.
    fn reap_expired_claims(&self) -> usize {
        let now = now_iso8601();
        let expired = match self.store.expired_claims(&now) {
            Ok(claims) => claims,
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": e.to_string()})),
                    "SOP maintenance: failed to read expired claims"
                );
                return 0;
            }
        };
        let mut reclaimed = 0;
        for token in &expired {
            if self.observed_pauses.contains(&token.run_id) {
                continue;
            }
            match self.store.release_claim(token) {
                Ok(()) => reclaimed += 1,
                Err(e) => ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": e.to_string()})),
                    "SOP maintenance: failed to release expired claim"
                ),
            }
        }
        reclaimed
    }

    /// Drop terminal runs beyond the retention policy (`max_finished_runs`).
    /// Best-effort; returns the number pruned.
    fn prune_terminal_runs(&self) -> usize {
        let policy = RetentionPolicy {
            max_terminal: self.config.max_finished_runs,
            keep_secs: None,
        };
        match self.store.prune(&policy) {
            Ok(n) => n,
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": e.to_string()})),
                    "SOP maintenance: failed to prune terminal runs"
                );
                0
            }
        }
    }

    /// Re-stamp a run's `waiting_since` to now (timeout escalation: the gate stays
    /// open but the clock resets so it re-surfaces, not self-approves).
    pub(crate) fn restamp_waiting_with_gate_event(
        &mut self,
        run_id: &str,
        event: &SopEventRecord,
    ) -> Result<()> {
        let previous = match self.active_runs.get_mut(run_id) {
            Some(run) => {
                let previous = run.waiting_since.clone();
                run.waiting_since = Some(now_iso8601());
                previous
            }
            None => return Ok(()),
        };
        // Persist the re-stamped clock with the escalation event as one durable
        // outcome; otherwise history could say the gate escalated while the
        // timeout clock still points at the old overdue instant.
        if let Err(e) = self.persist_active_with_gate_event(run_id, event) {
            if let Some(run) = self.active_runs.get_mut(run_id) {
                run.waiting_since = previous;
            }
            return Err(e);
        }
        Ok(())
    }

    /// The current step number of an active run (0 if absent). For ledger rows.
    pub(crate) fn run_current_step(&self, run_id: &str) -> u32 {
        self.active_runs
            .get(run_id)
            .map(|r| r.current_step)
            .unwrap_or(0)
    }

    // ── Test helpers ──────────────────────────────────────────────

    /// Replace loaded SOPs (for testing from other modules).
    // Available for cross-crate testing
    pub fn set_sops_for_test(&mut self, sops: Vec<Sop>) {
        self.sops = sops;
    }

    /// Replace the live `[sop.approval]` config (for testing a mid-flight reload from
    /// other modules) - so a test can revoke a group membership while a quorum gate is
    /// parked and assert the earlier voter stops counting.
    #[cfg(test)]
    pub(crate) fn set_approval_config_for_test(
        &mut self,
        approval: zeroclaw_config::schema::SopApprovalConfig,
    ) {
        self.config.approval = approval;
    }

    // ── Internal helpers ────────────────────────────────────────

    pub fn last_finished_run(&self, sop_name: &str) -> Option<&SopRun> {
        self.finished_runs
            .iter()
            .rev()
            .find(|r| r.sop_name == sop_name)
    }

    /// Attach the terminal cause to the run record itself, so a failed run
    /// carries its own explanation wherever it is read back from (the store,
    /// the Runs surface, `sop_status`) rather than only in a transcript that
    /// may not exist for daemon-driven SOPs. Only `Failed` gets a cause; other
    /// terminal statuses have nothing to explain.
    fn stamp_failure_reason(run: &mut SopRun, status: SopRunStatus, reason: Option<&str>) {
        if status == SopRunStatus::Failed {
            run.failure_reason = reason.map(str::to_string);
        }
    }

    /// Append the terminal `run_failed` audit row, mirroring the way the event
    /// log already explains gates and promotions. Emitted only after the
    /// terminal write succeeded, so a retained (failed-to-persist) run never
    /// leaves a phantom failure row behind.
    fn record_run_failed_event(&self, run_id: &str, status: SopRunStatus, reason: Option<&str>) {
        if status != SopRunStatus::Failed {
            return;
        }
        self.record_transition_event(
            run_id,
            "run_failed",
            reason.map(str::to_string),
            ::serde_json::json!({}),
        );
    }

    pub fn finish_run(
        &mut self,
        run_id: &str,
        status: SopRunStatus,
        reason: Option<String>,
    ) -> Result<SopRunAction> {
        let mut run = self
            .active_runs
            .get(run_id)
            .cloned()
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
        run.status = status;
        run.completed_at = Some(now_iso8601());
        Self::stamp_failure_reason(&mut run, status, reason.as_deref());
        let sop_name = run.sop_name.clone();
        let run_id_owned = run.run_id.clone();
        self.persist_terminal(&run)?;
        self.record_run_failed_event(run_id, status, reason.as_deref());
        self.claims_pending_persist.remove(run_id);
        self.claims_retained_after_terminal_rollback.remove(run_id);
        self.cancellation_finalization_ready.remove(run_id);
        self.step_budget_finalization_ready.remove(run_id);
        self.pending_orphan_settlements
            .pending
            .lock()
            .remove(run_id);
        self.active_runs.remove(run_id);
        self.metrics.record_run_complete(&run);
        // The park snapshot is purely a rehydration artifact: a terminal run must
        // not leave one behind claiming `paused_at_checkpoint`. Decisions and the
        // final status live in the run store / approval ledger, not the snapshot.
        self.remove_deterministic_state_file(&run);
        self.finished_runs.push(run);

        // Evict oldest finished runs when over capacity
        let max = self.config.max_finished_runs;
        if max > 0 && self.finished_runs.len() > max {
            let excess = self.finished_runs.len() - max;
            self.finished_runs.drain(..excess);
        }

        Ok(match status {
            SopRunStatus::Failed => SopRunAction::Failed {
                run_id: run_id_owned,
                sop_name,
                reason: reason.unwrap_or_default(),
            },
            SopRunStatus::Cancelled => SopRunAction::Cancelled {
                run_id: run_id_owned,
                sop_name,
            },
            _ => SopRunAction::Completed {
                run_id: run_id_owned,
                sop_name,
            },
        })
    }

    pub(crate) fn finish_run_with_gate_event(
        &mut self,
        run_id: &str,
        status: SopRunStatus,
        reason: Option<String>,
        event: &SopEventRecord,
    ) -> Result<SopRunAction> {
        let mut run = self
            .active_runs
            .get(run_id)
            .cloned()
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
        run.status = status;
        run.completed_at = Some(now_iso8601());
        Self::stamp_failure_reason(&mut run, status, reason.as_deref());
        let sop_name = run.sop_name.clone();
        let run_id_owned = run.run_id.clone();
        self.persist_terminal_with_gate_event(&run, event)?;
        self.record_run_failed_event(run_id, status, reason.as_deref());
        self.claims_pending_persist.remove(run_id);
        self.claims_retained_after_terminal_rollback.remove(run_id);
        self.cancellation_finalization_ready.remove(run_id);
        self.step_budget_finalization_ready.remove(run_id);
        self.pending_orphan_settlements
            .pending
            .lock()
            .remove(run_id);
        self.active_runs.remove(run_id);
        self.metrics.record_run_complete(&run);
        self.remove_deterministic_state_file(&run);
        self.finished_runs.push(run);

        let max = self.config.max_finished_runs;
        if max > 0 && self.finished_runs.len() > max {
            let excess = self.finished_runs.len() - max;
            self.finished_runs.drain(..excess);
        }

        Ok(match status {
            SopRunStatus::Failed => SopRunAction::Failed {
                run_id: run_id_owned,
                sop_name,
                reason: reason.unwrap_or_default(),
            },
            SopRunStatus::Cancelled => SopRunAction::Cancelled {
                run_id: run_id_owned,
                sop_name,
            },
            _ => SopRunAction::Completed {
                run_id: run_id_owned,
                sop_name,
            },
        })
    }

    pub(crate) fn clear_waiting_gate_with_event(
        &mut self,
        run_id: &str,
        event: &SopEventRecord,
    ) -> Result<SopRunAction> {
        let prior_run = self
            .active_runs
            .get(run_id)
            .cloned()
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
        let action = match self.clear_waiting_gate(run_id) {
            Ok(transition) => match transition {
                GateClearTransition::Active { action, follow_up } => {
                    if let Err(e) = self.persist_active_with_gate_event(run_id, event) {
                        self.active_runs.insert(run_id.to_string(), prior_run);
                        self.release_claim_on_park(run_id);
                        return Err(e);
                    }
                    if let Some(follow_up) = follow_up {
                        self.record_gate_resolution_follow_up(run_id, follow_up);
                    }
                    if matches!(*action, SopRunAction::ExecuteStep { .. }) {
                        self.note_step_dispatch(run_id);
                    }
                    *action
                }
                GateClearTransition::Terminal {
                    status,
                    reason,
                    follow_up,
                } => {
                    let action =
                        match self.finish_run_with_gate_event(run_id, status, reason, event) {
                            Ok(action) => action,
                            Err(e) => {
                                self.restore_prior_run(run_id, prior_run, &e);
                                self.release_claim_on_park(run_id);
                                return Err(e);
                            }
                        };
                    if let Some(follow_up) = follow_up {
                        self.record_gate_resolution_follow_up(run_id, follow_up);
                    }
                    action
                }
            },
            Err(e) => {
                self.restore_prior_run(run_id, prior_run, &e);
                self.release_claim_on_park(run_id);
                return Err(e);
            }
        };
        Ok(action)
    }

    // ── Out-of-band approval plane ──────────────────────────

    /// Read-only config access for the approval resolver.
    pub fn config(&self) -> &SopConfig {
        &self.config
    }

    /// The live `[sop.approval]` config - the single source of truth for approval
    /// groups and policies. The broker resolves membership/policy from this at
    /// use-time rather than holding a cloned copy that could drift on reload.
    pub fn approval_config(&self) -> &zeroclaw_config::schema::SopApprovalConfig {
        &self.config.approval
    }

    /// Fallible lookup for the approval policy that applies to the run's current
    /// parked step. `Ok(None)` means the step is intentionally unpoliced; `Err`
    /// means the live run/SOP/step state is unavailable and callers must fail
    /// closed rather than treating it as unpoliced.
    pub(crate) fn current_step_policy_lookup(&self, run_id: &str) -> Result<Option<String>> {
        let run = self
            .get_run(run_id)
            .ok_or_else(|| anyhow::Error::msg(format!("Active run not found: {run_id}")))?;
        let sop = self.get_sop(&run.sop_name).ok_or_else(|| {
            anyhow::Error::msg(format!("SOP '{}' no longer loaded", run.sop_name))
        })?;
        // Match the step by its `number`, NOT by vec position: routed / non-contiguous
        // step numbers mean position != number, and a positional lookup would read the
        // wrong step's policy (silently unpolicing a policied gate, or vice versa).
        let step = sop
            .steps
            .iter()
            .find(|s| s.number == run.current_step)
            .ok_or_else(|| {
                anyhow::Error::msg(format!(
                    "SOP '{}' no longer contains step {}",
                    run.sop_name, run.current_step
                ))
            })?;
        let Some(name) = step.policy.as_deref() else {
            return Ok(None);
        };
        let name = name.trim();
        // An empty/whitespace name means "no policy", same as the Markdown parser's
        // `policy:` bullet (mod.rs). Without this, a TOML `policy = ""` step would
        // deserialize as `Some("")` and the broker would treat it as a NAMED-but-absent
        // policy (fail closed, gate stuck waiting forever) instead of unpoliced -
        // diverging from the equivalent Markdown SOP, which normalizes to `None`.
        Ok((!name.is_empty()).then(|| name.to_string()))
    }

    /// The name of the approval policy that applies to the run's current step, if
    /// that step names one. Read surfaces collapse unavailable live state to
    /// `None`; the broker uses the fallible lookup above to fail closed.
    pub fn current_step_policy_name(&self, run_id: &str) -> Option<String> {
        self.current_step_policy_lookup(run_id).ok().flatten()
    }

    /// Classify a run's approval gate for `resolve_gate` (idempotency + typed
    /// not-found). `Running` (already approved) and terminal runs are
    /// `AlreadyResolved`; an unknown run or a non-`WaitingApproval` active status
    /// (e.g. a deterministic `PausedCheckpoint`, which `approve_step` owns) is
    /// `NotApplicable`.
    pub(crate) fn gate_state(&self, run_id: &str) -> GateState {
        if self.activation_rollback_pending(run_id) {
            return GateState::NotApplicable;
        }
        if let Some(run) = self.active_runs.get(run_id) {
            match run.status {
                SopRunStatus::WaitingApproval => GateState::Waiting {
                    step: run.current_step,
                },
                SopRunStatus::Running => GateState::AlreadyResolved,
                _ => GateState::NotApplicable,
            }
        } else if self.finished_runs.iter().any(|r| r.run_id == run_id) {
            GateState::AlreadyResolved
        } else {
            GateState::NotApplicable
        }
    }

    fn note_step_dispatch(&mut self, run_id: &str) {
        self.observed_pauses.remove(run_id);
        // Follow-up actions driven after the queue drains still belong to
        // its turn. A fresh tool turn replaces only the prior inline owner.
        let turn = LiveActionTurn::current();
        match self.local_drivers.get(run_id) {
            Some(LocalDriver::Headless) => return,
            Some(driver) if turn.is_none() && driver.is_live() => return,
            _ => {}
        }
        self.local_drivers
            .insert(run_id.to_owned(), LocalDriver::Inline(turn));
    }

    fn clear_inline_driver(&mut self, run_id: &str) {
        // Only the task's lease guard may release a headless driver.
        if matches!(self.local_drivers.get(run_id), Some(LocalDriver::Inline(_))) {
            self.local_drivers.remove(run_id);
        }
    }

    /// Take the headless-driver lease for `run_id`. Returns `false` when another
    /// driver already owns the run, in which case the caller must not execute
    /// its steps: the owning driver will reach the same next action itself.
    pub(crate) fn try_lease_headless_driver(&mut self, run_id: &str) -> bool {
        if matches!(self.local_drivers.get(run_id), Some(LocalDriver::Headless)) {
            return false;
        }
        self.local_drivers
            .insert(run_id.to_owned(), LocalDriver::Headless);
        self.observed_pauses.remove(run_id);
        true
    }

    /// Release the headless-driver lease taken by `try_lease_headless_driver`.
    /// Idempotent; releasing a lease that is not held is a no-op.
    pub(crate) fn release_headless_driver(&mut self, run_id: &str) {
        if matches!(self.local_drivers.get(run_id), Some(LocalDriver::Headless)) {
            self.local_drivers.remove(run_id);
        }
    }

    /// Ordered event/ledger history for a run (from the durable store).
    pub fn run_events(&self, run_id: &str) -> Result<Vec<SopEventRecord>, StoreError> {
        self.store.list_events(run_id)
    }

    /// Broker quorum: record an approver's vote on a still-waiting gate as
    /// an append-only ledger row (kind `gate_vote`, actor = the principal). Quorum is
    /// counted from these rows so votes are durable and survive a restart. Distinct
    /// from `gate_resolved`, which is appended only once the gate actually clears.
    ///
    /// IDEMPOTENT per `(run, step, policy, voter_key)`: a repeat vote by the same voter
    /// under the same policy is a no-op, so retries (e.g. an approver clicking twice
    /// while the gate is still pending quorum) do not grow the append-only log with
    /// duplicate rows. The count already dedups by `voter_key`, so this changes storage
    /// footprint, not the tally. A read failure is surfaced (fail-closed) rather than
    /// risking a duplicate append.
    pub(crate) fn record_gate_vote(
        &self,
        run_id: &str,
        step: u32,
        policy: &str,
        gate_revision: u32,
        principal: &super::approval::ApprovalPrincipal,
    ) -> Result<(), StoreError> {
        self.record_gate_vote_scoped(
            run_id,
            step,
            policy,
            Some(gate_revision),
            None,
            None,
            principal,
        )
    }

    /// Record a quorum vote for a deterministic checkpoint presentation. Checkpoint
    /// votes must be scoped tighter than approval-gate votes because the same step
    /// can be answered with materially different public-mutation decisions.
    pub(crate) fn record_checkpoint_gate_vote(
        &self,
        run_id: &str,
        step: u32,
        policy: &str,
        checkpoint_revision: u32,
        decision_label: &str,
        decision_identity: &str,
        principal: &super::approval::ApprovalPrincipal,
    ) -> Result<(), StoreError> {
        self.record_gate_vote_scoped(
            run_id,
            step,
            policy,
            Some(checkpoint_revision),
            Some(decision_label),
            Some(decision_identity),
            principal,
        )
    }

    fn record_gate_vote_scoped(
        &self,
        run_id: &str,
        step: u32,
        policy: &str,
        gate_revision: Option<u32>,
        decision_label: Option<&str>,
        decision_identity: Option<&str>,
        principal: &super::approval::ApprovalPrincipal,
    ) -> Result<(), StoreError> {
        let voter_key = principal.voter_key();
        if self.gate_votes_for_step(run_id, step)?.iter().any(|vote| {
            vote.voter_key == voter_key
                && vote.policy.as_deref() == Some(policy)
                && vote.gate_revision == gate_revision
                && vote.decision_identity.as_deref() == decision_identity
        }) {
            return Ok(());
        }
        let mut payload = serde_json::json!({
            "step": step,
            "source": principal.source_label(),
            "policy": policy,
            "identity": principal.identity,
        });
        if let Some(object) = payload.as_object_mut() {
            if let Some(revision) = gate_revision {
                object.insert(
                    "gate_revision".to_string(),
                    serde_json::Value::Number(revision.into()),
                );
                if decision_identity.is_some() {
                    object.insert(
                        "checkpoint_revision".to_string(),
                        serde_json::Value::Number(revision.into()),
                    );
                }
            }
            if let Some(label) = decision_label {
                object.insert(
                    "decision".to_string(),
                    serde_json::Value::String(label.to_string()),
                );
            }
            if let Some(identity) = decision_identity {
                object.insert(
                    "decision_identity".to_string(),
                    serde_json::Value::String(identity.to_string()),
                );
            }
        }
        let ev = SopEventRecord {
            run_id: run_id.to_string(),
            seq: 0,
            ts: now_iso8601(),
            kind: "gate_vote".to_string(),
            // `voter_key()` deliberately collapses `Http`/`Ws` to one canonical
            // `gateway:<id>` voter (same paired token, two transports = one voter),
            // while the agent/CLI sources stay distinct. See `ApprovalPrincipal::
            // voter_key`'s own doc for the full canonicalization rationale.
            actor: Some(voter_key),
            reason: None,
            // `policy` scopes the vote to the policy in effect when it was cast, and
            // the broker revalidates membership using source, identity and, for
            // channel votes, the channel key in the canonical actor.
            payload,
        };
        self.store.append_event(&ev).map(|_| ())
    }

    /// Broker quorum: the recorded approval votes on `run_id` AT `step`, read
    /// from the append-only `gate_vote` ledger rows. Each row carries the canonical
    /// `voter_key` (source-qualified, `Http`/`Ws` collapsed - see
    /// [`super::approval::ApprovalPrincipal::voter_key`]) plus the `policy` in effect
    /// when the vote was cast and the voter's source and identity. The voter key
    /// also carries the channel scope. The broker owns the tally (scope to
    /// the current policy, revalidate membership, then dedup by `voter_key`) because
    /// the policy/group/resolver live there; the engine only surfaces the durable rows.
    ///
    /// A read failure is SURFACED, never collapsed to an empty tally: an unreadable
    /// ledger must fail the resolve closed (gate stays waiting for a retry), not report
    /// a bogus zero quorum after a vote was durably appended.
    pub(crate) fn gate_votes_for_step(
        &self,
        run_id: &str,
        step: u32,
    ) -> Result<Vec<GateVote>, StoreError> {
        let events = self.store.list_events(run_id).map_err(|e| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "run_id": run_id,
                        "step": step,
                        "error": e.to_string(),
                    })),
                "SOP engine: quorum voter count could not read the gate ledger (fail-closed, gate stays waiting)"
            );
            e
        })?;
        let mut votes: Vec<GateVote> = Vec::new();
        for ev in events {
            if ev.kind == "gate_vote"
                && ev.payload.get("step").and_then(|s| s.as_u64()) == Some(u64::from(step))
                && let Some(voter_key) = ev.actor
            {
                let str_field = |k: &str| {
                    ev.payload
                        .get(k)
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                };
                votes.push(GateVote {
                    voter_key,
                    policy: str_field("policy"),
                    source: str_field("source"),
                    identity: str_field("identity"),
                    gate_revision: ev
                        .payload
                        .get("gate_revision")
                        .or_else(|| ev.payload.get("checkpoint_revision"))
                        .and_then(|value| value.as_u64())
                        .and_then(|value| u32::try_from(value).ok()),
                    checkpoint_revision: ev
                        .payload
                        .get("checkpoint_revision")
                        .and_then(|value| value.as_u64())
                        .and_then(|value| u32::try_from(value).ok()),
                    decision_identity: str_field("decision_identity"),
                });
            }
        }
        Ok(votes)
    }

    /// Record the approval completion metric at the gate-clearing chokepoint, so
    /// every principal (agent tool, CLI, gateway, WS, timeout) meters identically
    /// and the live counters agree with `SopMetricsCollector::rebuild_from_persistence`.
    /// `is_system` (the timeout principal) is metered as a timeout auto-approval;
    /// any other principal is a human approval. No-op if the run is gone.
    pub(crate) fn record_approval_metric(&self, run_id: &str, is_system: bool) {
        let Some(run) = self.get_run(run_id) else {
            return;
        };
        if is_system {
            self.metrics
                .record_timeout_auto_approve(&run.sop_name, &run.run_id);
        } else {
            self.metrics.record_approval(&run.sop_name, &run.run_id);
        }
    }

    pub fn resolve_gate(
        &mut self,
        run_id: &str,
        decision: super::approval::ApprovalDecision,
        principal: super::approval::ApprovalPrincipal,
    ) -> Result<super::approval::ResolveOutcome> {
        self.refuse_stale_gate_copy(run_id)?;
        super::approval::resolve::resolve_gate(self, run_id, decision, principal)
    }
}

/// A recorded approval vote on a waiting gate (one `gate_vote` ledger row), as
/// surfaced by [`SopEngine::gate_votes_for_step`]. The broker scopes the tally to
/// the current `policy`, revalidates each voter against the
/// current required group, then dedups by `voter_key`.
pub(crate) struct GateVote {
    /// Canonical quorum-distinctness key (`Http`/`Ws` collapsed to `gateway`).
    pub voter_key: String,
    /// The `[sop.approval].policies.<name>` in effect when the vote was cast, or
    /// `None` for a vote recorded before this field existed (never counts toward a
    /// named current policy).
    pub policy: Option<String>,
    /// The voter's transport source label for membership revalidation.
    pub source: Option<String>,
    /// The voter's recorded identity (paired-token subject / agent alias / OS user),
    /// for membership revalidation. Recorded, not trusted.
    pub identity: Option<String>,
    /// Gate presentation revision used to prevent stale votes from a prior visit.
    pub gate_revision: Option<u32>,
    /// Checkpoint presentation revision, absent for ordinary approval-gate votes.
    pub checkpoint_revision: Option<u32>,
    /// Canonical hash identifying the exact positive checkpoint decision payload.
    pub decision_identity: Option<String>,
}

/// Classification of a run's approval-gate state, for `resolve_gate`.
pub(crate) enum GateState {
    /// Waiting on approval at this step number (resolvable).
    Waiting { step: u32 },
    /// Already resolved (running after approve, or terminal) - idempotent no-op.
    AlreadyResolved,
    /// Not a waiting-approval gate (unknown run, or a non-WaitingApproval status
    /// such as a deterministic `PausedCheckpoint`, which `approve_step` owns).
    NotApplicable,
}

// ── Trigger matching ────────────────────────────────────────────

/// Check whether a single trigger definition matches an incoming event.
///
/// Source class is the cheap gate: a trigger can only match an event from its
/// own source. Past that, matching is the trigger's own responsibility via its
/// `TriggerBehavior`, so there is no per-source logic to drift here.
fn trigger_matches(trigger: &SopTrigger, event: &SopEvent) -> bool {
    trigger.source() == event.source && trigger.behavior().matches(event)
}

/// Match a channel trigger against an event topic. Two producer forms are
/// accepted through the shared [`ChannelSopTopic`] grammar: the plain
/// `channel` / `channel/alias` form used by agent-loop message triggers, and
/// the forge form `channel.alias:event_type`. Channel type compares
/// case-insensitively; an aliased trigger requires an exact alias, an
/// alias-less trigger matches any instance. No topic fails closed. The
/// `event_type` (forge form) is left for an authored `condition` to match.
pub(crate) fn channel_trigger_topic_matches(
    channel: &str,
    alias: Option<&str>,
    topic: Option<&str>,
) -> bool {
    let Some(topic) = topic else {
        return false;
    };
    let (topic_channel, topic_alias, _event_type) =
        zeroclaw_api::channel::ChannelSopTopic::parse(topic);
    if !topic_channel.eq_ignore_ascii_case(channel) {
        return false;
    }
    match alias {
        Some(a) => topic_alias.is_some_and(|ta| ta == a),
        None => true,
    }
}

pub(crate) fn calendar_trigger_matches(
    calendar_source: &str,
    calendar_ids: &[String],
    event: &SopEvent,
) -> bool {
    if event.topic.as_deref() != Some(CALENDAR_NO_SHOW_TOPIC) {
        return false;
    }

    let Some(payload) = event.payload.as_deref() else {
        return false;
    };
    let Ok(payload) = serde_json::from_str::<CalendarNoShowEvent>(payload) else {
        return false;
    };

    if payload.calendar_source != calendar_source {
        return false;
    }

    if calendar_ids.is_empty() {
        return true;
    }

    calendar_ids.iter().any(|id| id == &payload.calendar_id)
}

/// Simple MQTT topic matching with `+` (single-level) and `#` (multi-level) wildcards.
pub(crate) fn mqtt_topic_matches(pattern: &str, topic: &str) -> bool {
    let pat_parts: Vec<&str> = pattern.split('/').collect();
    let top_parts: Vec<&str> = topic.split('/').collect();

    let mut pi = 0;
    let mut ti = 0;

    while pi < pat_parts.len() && ti < top_parts.len() {
        match pat_parts[pi] {
            "#" => return true, // multi-level wildcard matches everything remaining
            "+" => {
                // single-level wildcard matches one segment
                pi += 1;
                ti += 1;
            }
            seg => {
                if seg != top_parts[ti] {
                    return false;
                }
                pi += 1;
                ti += 1;
            }
        }
    }

    // Both must be fully consumed (unless pattern ended with #)
    pi == pat_parts.len() && ti == top_parts.len()
}

/// AMQP topic-exchange routing-key matching. Keys are `.`-delimited words;
/// `*` matches exactly one word and `#` matches zero or more words. A `#` that
/// can absorb zero segments is what distinguishes this from MQTT matching.
pub(crate) fn amqp_routing_key_matches(pattern: &str, key: &str) -> bool {
    let pat: Vec<&str> = pattern.split('.').collect();
    let words: Vec<&str> = key.split('.').collect();
    amqp_match_from(&pat, &words)
}

fn amqp_match_from(pat: &[&str], words: &[&str]) -> bool {
    match pat.first() {
        None => words.is_empty(),
        Some(&"#") => (0..=words.len()).any(|skip| amqp_match_from(&pat[1..], &words[skip..])),
        Some(&"*") => !words.is_empty() && amqp_match_from(&pat[1..], &words[1..]),
        Some(seg) => {
            !words.is_empty() && *seg == words[0] && amqp_match_from(&pat[1..], &words[1..])
        }
    }
}

/// Glob match a filesystem trigger `pattern` against a normalized `path`,
/// supporting `*` (single segment) and `**` (recursive) wildcards via the
/// `glob` crate. A bare directory pattern also matches paths nested beneath it.
///
/// Both sides are compared with every platform separator spelled `/`. Watchers
/// report Windows paths with `\`, which the nested-path check would otherwise
/// never see as a separator; on Unix `\` is an ordinary filename character and
/// is left alone.
pub(crate) fn filesystem_path_matches(pattern: &str, path: &str) -> bool {
    let pattern = with_forward_separators(pattern);
    let path = with_forward_separators(path);
    if let Ok(compiled) = glob::Pattern::new(&pattern)
        && compiled.matches(&path)
    {
        return true;
    }
    let prefix = pattern.trim_end_matches('/');
    path == prefix || path.starts_with(&format!("{prefix}/"))
}

fn with_forward_separators(path: &str) -> String {
    path.chars()
        .map(|c| if std::path::is_separator(c) { '/' } else { c })
        .collect()
}

/// Whether the payload's `event` field names one of the trigger's listed kinds.
pub(crate) fn filesystem_event_listed(
    events: &[FilesystemEventKind],
    payload: Option<&str>,
) -> bool {
    let Some(payload) = payload else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(payload) else {
        return false;
    };
    let Some(kind) = value.get("event").and_then(|e| e.as_str()) else {
        return false;
    };
    events.iter().any(|e| e.to_string() == kind)
}

// ── Execution mode resolution ───────────────────────────────────

/// The SOP as one run gates it: a mode decided at dispatch replaces the
/// authored mode. Step-level `mode`, `requires_confirmation`, and checkpoints
/// are untouched, so a decision can never remove a per-step gate.
fn sop_for_run(sop: &Sop, decided_mode: Option<SopExecutionMode>) -> std::borrow::Cow<'_, Sop> {
    match decided_mode {
        Some(mode) if mode != sop.execution_mode => {
            let mut sop = sop.clone();
            sop.execution_mode = mode;
            std::borrow::Cow::Owned(sop)
        }
        _ => std::borrow::Cow::Borrowed(sop),
    }
}

/// Whether the run has executed a step. A supervised run gates once, before
/// its first executed step; a step that an earlier `decide` answer (or a route)
/// skipped never executes, so it must not consume that single gate. Recorded
/// results are the only durable evidence: a step parked at its gate has none.
fn run_has_executed_step(run: &SopRun) -> bool {
    run.step_results.iter().any(|result| {
        matches!(
            result.status,
            SopStepStatus::Completed | SopStepStatus::Failed
        )
    })
}

fn execution_mode_needs_approval(mode: SopExecutionMode, sop: &Sop, run_started: bool) -> bool {
    match mode {
        // Deterministic mode is handled via start_deterministic_run;
        // if we reach here via the standard path, treat as Auto.
        SopExecutionMode::Auto | SopExecutionMode::Deterministic => false,
        SopExecutionMode::Supervised => {
            // Supervised: approval once, before the first step that actually runs
            !run_started
        }
        SopExecutionMode::StepByStep => true,
        SopExecutionMode::PriorityBased => match sop.priority {
            // [SEC-FLIP] Critical/High are the MOST dangerous runs, so they MUST
            // gate (was `=> false`, an inversion that auto-ran the riskiest SOPs).
            SopPriority::Critical | SopPriority::High => true,
            SopPriority::Normal | SopPriority::Low => {
                // Supervised behavior for normal/low
                !run_started
            }
        },
    }
}

fn step_requires_approval_gate(sop: &Sop, step: &SopStep, run_started: bool) -> bool {
    if step.requires_confirmation {
        return true;
    }

    let effective_mode = step.mode.unwrap_or(sop.execution_mode);
    execution_mode_needs_approval(sop.execution_mode, sop, run_started)
        || execution_mode_needs_approval(effective_mode, sop, run_started)
}

fn pending_step_blocks_direct_advance(sop: &Sop, step: &SopStep, run_started: bool) -> bool {
    step.kind == SopStepKind::Checkpoint || step_requires_approval_gate(sop, step, run_started)
}

/// Determine the action for a step based on the effective execution mode.
/// Executable actions capture their authority admission here, before any
/// caller can queue or spawn them. Approval actions remain lease-free while
/// parked and acquire only when the gate produces the resumed action.
fn resolve_step_action(
    capability: Option<&AgentExecutionCapability>,
    sop: &Sop,
    step: &SopStep,
    run_id: String,
    context: String,
    run_started: bool,
) -> SopRunAction {
    let mut step = step.clone();
    step.agent = step
        .effective_agent(sop.agent.as_deref())
        .map(str::to_string);
    let step = &step;

    if step_requires_approval_gate(sop, step, run_started) {
        SopRunAction::WaitApproval {
            run_id,
            step: step.clone(),
            context,
        }
    } else {
        execute_step_action(capability, sop, step, run_id, context)
    }
}

fn execute_step_action(
    capability: Option<&AgentExecutionCapability>,
    sop: &Sop,
    step: &SopStep,
    run_id: String,
    context: String,
) -> SopRunAction {
    let mut step = step.clone();
    step.agent = step
        .effective_agent(sop.agent.as_deref())
        .map(str::to_string);
    SopRunAction::ExecuteStep {
        run_id,
        step,
        context,
        execution_witness: capability.map(SopExecutionWitness::capture),
    }
}

// ── Step context formatting ─────────────────────────────────────

/// Build the structured context message that gets injected into the agent.
fn format_step_context(sop: &Sop, run: &SopRun, step: &SopStep, config: &SopConfig) -> String {
    let mut ctx = format!(
        "[SOP: {} (run {}) — Step {} of {}]\n\n",
        sop.name, run.run_id, step.number, run.total_steps
    );

    let marker_id = if run.frame_marker_id.is_empty() {
        run.run_id.as_str()
    } else {
        run.frame_marker_id.as_str()
    };
    ctx.push_str(&ContentSafety::from_sop_config(config).frame_for_context(
        run.trigger_event.payload.as_deref(),
        run.trigger_event.topic.as_deref(),
        run.trigger_event.source,
        marker_id,
    ));

    // Previous step summary. A step skipped by its decision passes its input
    // along, so the summary is the last step that actually ran.
    if let Some(prev) = run
        .step_results
        .iter()
        .rev()
        .find(|result| !is_decision_skip(result))
    {
        let _ = writeln!(
            ctx,
            "Previous: Step {} {} — {}",
            prev.step_number, prev.status, prev.output
        );
    }

    let _ = write!(ctx, "\nCurrent step: **{}**\n{}\n", step.title, step.body);

    if !step.suggested_tools.is_empty() {
        let _ = write!(
            ctx,
            "\nSuggested tools: {}\n",
            step.suggested_tools.join(", ")
        );
    }

    ctx.push_str("\nWhen done, report your result.\n");

    ctx
}

pub(crate) fn step_input_value(run: &SopRun, step_number: u32) -> Value {
    // A step skipped by its decision produced no output, so it passes the
    // input along: the next step sees the last real result (or the trigger).
    let last_real = run
        .step_results
        .iter()
        .rev()
        .find(|result| !is_decision_skip(result));
    if step_number <= 1 || last_real.is_none() {
        return run
            .trigger_event
            .payload
            .as_deref()
            .map(jsonish_value)
            .unwrap_or(Value::Null);
    }

    last_real.map(step_result_value).unwrap_or(Value::Null)
}

/// Prefix of the recorded output for a step skipped by its decision.
const DECISION_SKIP_PREFIX: &str = "skipped by decision:";

fn is_decision_skip(result: &SopStepResult) -> bool {
    result.status == SopStepStatus::Skipped && result.output.starts_with(DECISION_SKIP_PREFIX)
}

/// Why a conditional-part step does not apply to this run, if it does not:
/// its own `decide` question was answered below `part_threshold`, or the step
/// its `unless_decided` names was answered at or above it. A missing answer
/// (model unavailable or malformed) never skips.
fn decision_skip_reason(
    sop: &Sop,
    step: &SopStep,
    decisions: &std::collections::BTreeMap<u32, f64>,
) -> Option<String> {
    let threshold = sop.decision.as_ref().map_or(0.5, |d| d.part_threshold);
    if let (Some(question), Some(p)) = (&step.decide, decisions.get(&step.number))
        && *p < threshold
    {
        // The question can carry long context; the reason names it, not repeats it.
        let question = if question.chars().nth(80).is_some() {
            let head: String = question.chars().take(80).collect();
            format!("{head}…")
        } else {
            question.clone()
        };
        return Some(format!(
            "{DECISION_SKIP_PREFIX} answered no to \"{question}\" (p(yes) {p:.2} < {threshold:.2})"
        ));
    }
    if let Some(n) = step.unless_decided
        && let Some(p) = decisions.get(&n)
        && *p >= threshold
    {
        return Some(format!(
            "{DECISION_SKIP_PREFIX} step {n}'s question was answered yes (p(yes) {p:.2} >= {threshold:.2})"
        ));
    }
    None
}

/// Gate re-presentations per checkpoint a `Revise` may spend before the gate
/// insists on approve / edit / deny. Bounds operator-driven model spend.
pub(crate) const MAX_GATE_REVISIONS: u32 = 3;

/// The input that fed `step_number` when it originally ran: the output of the
/// step completed immediately BEFORE it in EXECUTION order (`step_results` is
/// append-only, so vec order IS execution order — numeric order would lie under
/// `Goto` routing), or the trigger payload when nothing ran before it. Used to
/// replay a step (a gate `Revise` re-draft) with exactly what it saw the first
/// time.
pub(crate) fn replay_input_for_step(run: &SopRun, step_number: u32) -> Value {
    let executed_at = run
        .step_results
        .iter()
        .rposition(|r| r.step_number == step_number && r.status == SopStepStatus::Completed);
    executed_at
        .and_then(|idx| {
            run.step_results[..idx]
                .iter()
                .rev()
                .find(|r| r.status == SopStepStatus::Completed)
                .map(step_result_value)
        })
        .unwrap_or_else(|| {
            run.trigger_event
                .payload
                .as_deref()
                .map(jsonish_value)
                .unwrap_or(Value::Null)
        })
}

fn retry_input_value(run: &SopRun, step_number: u32) -> Value {
    if step_number <= 1 {
        return run
            .trigger_event
            .payload
            .as_deref()
            .map(jsonish_value)
            .unwrap_or(Value::Null);
    }

    run.step_results
        .iter()
        .rev()
        .find(|result| {
            result.status == SopStepStatus::Completed && result.step_number != step_number
        })
        .map(step_result_value)
        .unwrap_or(Value::Null)
}

fn step_result_value(result: &SopStepResult) -> Value {
    jsonish_value(&result.output)
}

fn declared_step_output_value(step: &SopStep, raw: &str) -> Value {
    let schema = step
        .schema
        .as_ref()
        .and_then(|schema| schema.output.as_ref());
    super::rundata::parse_step_output_value(raw, schema)
}

fn forge_comment_input_matches_checkpoint_output(
    input: &Value,
    checkpoint_result: &SopStepResult,
) -> bool {
    let Ok(target) = super::capability::resolve_forge_comment_target(input) else {
        return false;
    };
    let approved = step_result_value(checkpoint_result);
    let Some(approved) = approved.as_object() else {
        return false;
    };
    let approved_repo = approved
        .get("repo")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|repo| !repo.is_empty());
    let approved_number = approved.get("number").and_then(Value::as_u64);
    let approved_body = approved.get("body").and_then(Value::as_str);
    let approved_channel = approved
        .get("channel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|channel| !channel.is_empty());
    let channel_matches = match target.channel {
        Some(channel) => approved_channel == Some(channel),
        None => true,
    };

    approved_repo == Some(target.repo)
        && approved_number == Some(target.number)
        && approved_body == Some(target.body)
        && channel_matches
}

fn jsonish_value(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
}

// ── Utilities ───────────────────────────────────────────────────

pub fn now_iso8601() -> String {
    // Use chrono if available, otherwise fallback to SystemTime
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    // Simple UTC timestamp without chrono dependency
    let secs = now.as_secs();
    let days = secs / 86400;
    let time_secs = secs % 86400;
    let hours = time_secs / 3600;
    let minutes = (time_secs % 3600) / 60;
    let seconds = time_secs % 60;

    // Days since epoch to Y-M-D (simplified — good enough for run IDs)
    let (year, month, day) = days_to_ymd(days);
    format!("{year:04}-{month:02}-{day:02}T{hours:02}:{minutes:02}:{seconds:02}Z")
}

/// Convert days since Unix epoch to (year, month, day).
fn days_to_ymd(mut days: u64) -> (u64, u64, u64) {
    // Algorithm from https://howardhinnant.github.io/date_algorithms.html
    days += 719_468;
    let era = days / 146_097;
    let doe = days - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

fn is_terminal_status(status: SopRunStatus) -> bool {
    matches!(
        status,
        SopRunStatus::Completed | SopRunStatus::Failed | SopRunStatus::Cancelled
    )
}

/// A1: whether a run in `active_runs` currently occupies an execution slot (holds
/// a store CAS claim). A run parked by an operator or at an authored gate
/// releases its claim on park, so it does NOT hold a slot; every other non-terminal
/// status does. Keeps the in-memory admission fallback aligned with the store's
/// `claim_counts`, which counts only live (executing) claims.
fn holds_exec_claim(status: SopRunStatus) -> bool {
    !is_authored_park(status) && status != SopRunStatus::PausedByOperator
}

fn is_authored_park(status: SopRunStatus) -> bool {
    matches!(
        status,
        SopRunStatus::WaitingApproval | SopRunStatus::PausedCheckpoint
    )
}

/// Check if enough time has elapsed since a timestamp string.
fn cooldown_elapsed(completed_at: &str, cooldown_secs: u64) -> bool {
    // Parse the ISO-8601 timestamp we generate
    let completed = parse_iso8601_secs(completed_at);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    match completed {
        Some(ts) => now.saturating_sub(ts) >= cooldown_secs,
        None => true, // Can't parse timestamp; allow start
    }
}

/// Minimal ISO-8601 parser returning seconds since epoch.
fn parse_iso8601_secs(input: &str) -> Option<u64> {
    // Expected format: YYYY-MM-DDTHH:MM:SSZ
    let input = input.trim_end_matches('Z');
    let parts: Vec<&str> = input.split('T').collect();
    if parts.len() != 2 {
        return None;
    }
    let date_parts: Vec<u64> = parts[0].split('-').filter_map(|p| p.parse().ok()).collect();
    let time_parts: Vec<u64> = parts[1].split(':').filter_map(|p| p.parse().ok()).collect();
    if date_parts.len() != 3 || time_parts.len() != 3 {
        return None;
    }
    let (year, month, day) = (date_parts[0], date_parts[1], date_parts[2]);
    let (hour, min, sec) = (time_parts[0], time_parts[1], time_parts[2]);

    // Reverse of days_to_ymd: compute days since epoch
    let year_adj = if month <= 2 { year - 1 } else { year };
    let month_adj = if month > 2 { month - 3 } else { month + 9 };
    let era = year_adj / 400;
    let yoe = year_adj - era * 400;
    let doy = (153 * month_adj + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;

    Some(days * 86400 + hour * 3600 + min * 60 + sec)
}

#[cfg(test)]
mod tests {
    use super::super::store::ProposalKind;
    use super::*;
    use crate::sop::approval::{ApprovalDecision, ApprovalPrincipal, ResolveOutcome};
    use crate::sop::step_contract::StepFailure;
    use crate::sop::types::{SopExecutionMode, StepSchema};
    use std::collections::BTreeMap;

    /// Clear a WaitingApproval gate through the production out-of-band chokepoint
    /// (a CLI principal), returning the resumed action. Mirrors what a real
    /// `zeroclaw sop approve` does, replacing the old `approve_step` agent path.
    fn approve_gate_cli(engine: &mut SopEngine, run_id: &str) -> SopRunAction {
        match engine
            .resolve_gate(
                run_id,
                ApprovalDecision::Approve,
                ApprovalPrincipal::cli(None),
            )
            .unwrap()
        {
            ResolveOutcome::Resumed(action) => *action,
            other => panic!("expected Resumed, got {other:?}"),
        }
    }

    fn manual_event() -> SopEvent {
        SopEvent {
            source: SopTriggerSource::Manual,
            topic: None,
            payload: None,
            timestamp: now_iso8601(),
        }
    }

    fn mqtt_event(topic: &str, payload: &str) -> SopEvent {
        SopEvent {
            source: SopTriggerSource::Mqtt,
            topic: Some(topic.into()),
            payload: Some(payload.into()),
            timestamp: now_iso8601(),
        }
    }

    fn test_sop(name: &str, mode: SopExecutionMode, priority: SopPriority) -> Sop {
        Sop {
            name: name.into(),
            description: format!("Test SOP: {name}"),
            version: "1.0.0".into(),
            priority,
            execution_mode: mode,
            triggers: vec![SopTrigger::Manual],
            steps: vec![
                SopStep {
                    number: 1,
                    title: "Step one".into(),
                    body: "Do step one".into(),
                    suggested_tools: vec!["shell".into()],
                    requires_confirmation: false,
                    kind: SopStepKind::default(),
                    schema: None,
                    ..SopStep::default()
                },
                SopStep {
                    number: 2,
                    title: "Step two".into(),
                    body: "Do step two".into(),
                    suggested_tools: vec![],
                    requires_confirmation: false,
                    kind: SopStepKind::default(),
                    schema: None,
                    ..SopStep::default()
                },
            ],
            cooldown_secs: 0,
            max_concurrent: 1,
            location: None,
            deterministic: false,
            admission_policy: crate::sop::types::SopAdmissionPolicy::Parallel,
            max_pending_approvals: 0,
            agent: None,
            decision: None,
        }
    }

    fn engine_with_sops(sops: Vec<Sop>) -> SopEngine {
        engine_with_config_sops(SopConfig::default(), sops)
    }

    fn engine_with_config_sops(config: SopConfig, sops: Vec<Sop>) -> SopEngine {
        let mut engine = SopEngine::new(config);
        engine.sops = sops;
        engine
    }

    fn required_object_schema(key: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "required": [key]
        })
    }

    /// Extract run_id from any SopRunAction variant.
    fn extract_run_id(action: &SopRunAction) -> &str {
        match action {
            SopRunAction::ExecuteStep { run_id, .. }
            | SopRunAction::WaitApproval { run_id, .. }
            | SopRunAction::DeterministicStep { run_id, .. }
            | SopRunAction::CheckpointWait { run_id, .. }
            | SopRunAction::Pending { run_id, .. }
            | SopRunAction::Completed { run_id, .. }
            | SopRunAction::Cancelled { run_id, .. }
            | SopRunAction::Failed { run_id, .. } => run_id,
        }
    }

    /// Get the first active run_id from the engine (for tests with a single run).
    fn first_active_run_id(engine: &SopEngine) -> String {
        engine
            .active_runs()
            .keys()
            .next()
            .expect("expected at least one active run")
            .clone()
    }

    // ── Trigger matching ────────────────────────────────

    #[test]
    fn match_manual_trigger() {
        let engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )]);
        let matches = engine.match_trigger(&manual_event());
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].name, "s1");
    }

    #[test]
    fn no_match_for_wrong_source() {
        let engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )]);
        let event = mqtt_event("sensors/temp", "{}");
        let matches = engine.match_trigger(&event);
        assert!(matches.is_empty());
    }

    fn channel_event(topic: &str, payload: &str) -> SopEvent {
        SopEvent {
            source: SopTriggerSource::Channel,
            topic: Some(topic.into()),
            payload: Some(payload.into()),
            timestamp: now_iso8601(),
        }
    }

    fn channel_sop(name: &str, alias: Option<&str>, condition: Option<&str>) -> Sop {
        let mut sop = test_sop(name, SopExecutionMode::Auto, SopPriority::Normal);
        sop.triggers = vec![SopTrigger::Channel {
            channel: "telegram".into(),
            alias: alias.map(str::to_string),
            condition: condition.map(str::to_string),
        }];
        sop
    }

    #[test]
    fn channel_trigger_matches_channel_type_case_insensitive() {
        let engine = engine_with_sops(vec![channel_sop("s1", None, None)]);
        assert_eq!(
            engine.match_trigger(&channel_event("telegram", "{}")).len(),
            1
        );
        assert_eq!(
            engine.match_trigger(&channel_event("Telegram", "{}")).len(),
            1
        );
        assert!(
            engine
                .match_trigger(&channel_event("discord", "{}"))
                .is_empty()
        );
    }

    #[test]
    fn channel_trigger_without_alias_matches_any_instance() {
        let engine = engine_with_sops(vec![channel_sop("s1", None, None)]);
        assert_eq!(
            engine
                .match_trigger(&channel_event("telegram/prod", "{}"))
                .len(),
            1
        );
        assert_eq!(
            engine.match_trigger(&channel_event("telegram", "{}")).len(),
            1
        );
    }

    #[test]
    fn channel_trigger_with_alias_requires_exact_alias() {
        let engine = engine_with_sops(vec![channel_sop("s1", Some("prod"), None)]);
        assert_eq!(
            engine
                .match_trigger(&channel_event("telegram/prod", "{}"))
                .len(),
            1
        );
        assert!(
            engine
                .match_trigger(&channel_event("telegram/backup", "{}"))
                .is_empty()
        );
        assert!(
            engine
                .match_trigger(&channel_event("telegram", "{}"))
                .is_empty(),
            "aliased trigger must not match an alias-less topic"
        );
    }

    #[test]
    fn channel_trigger_without_topic_fails_closed() {
        let engine = engine_with_sops(vec![channel_sop("s1", None, None)]);
        let event = SopEvent {
            source: SopTriggerSource::Channel,
            topic: None,
            payload: None,
            timestamp: now_iso8601(),
        };
        assert!(engine.match_trigger(&event).is_empty());
    }

    #[test]
    fn channel_trigger_condition_filters_by_payload() {
        let engine = engine_with_sops(vec![channel_sop("s1", None, Some("$.kind == \"deploy\""))]);
        assert_eq!(
            engine
                .match_trigger(&channel_event("telegram", "{\"kind\":\"deploy\"}"))
                .len(),
            1
        );
        assert!(
            engine
                .match_trigger(&channel_event("telegram", "{\"kind\":\"chat\"}"))
                .is_empty()
        );
    }

    #[test]
    fn wants_source_reflects_loaded_trigger_sources() {
        let engine = engine_with_sops(vec![channel_sop("s1", None, None)]);
        assert!(engine.wants_source(SopTriggerSource::Channel));
        assert!(!engine.wants_source(SopTriggerSource::Mqtt));
        assert!(!engine.wants_source(SopTriggerSource::Amqp));

        let empty = engine_with_sops(vec![]);
        assert!(!empty.wants_source(SopTriggerSource::Channel));
    }

    fn amqp_event(routing_key: &str, payload: &str) -> SopEvent {
        SopEvent {
            source: SopTriggerSource::Amqp,
            topic: Some(routing_key.into()),
            payload: Some(payload.into()),
            timestamp: now_iso8601(),
        }
    }

    #[test]
    fn amqp_routing_key_exact_star_hash() {
        assert!(amqp_routing_key_matches("a.b.c", "a.b.c"));
        assert!(!amqp_routing_key_matches("a.b.c", "a.b"));
        assert!(amqp_routing_key_matches("a.*.c", "a.b.c"));
        assert!(!amqp_routing_key_matches("a.*.c", "a.b.b.c"));
        assert!(amqp_routing_key_matches("a.#", "a.b.c.d"));
        assert!(amqp_routing_key_matches("a.#", "a"));
        assert!(amqp_routing_key_matches("#", ""));
        assert!(amqp_routing_key_matches("a.#.d", "a.d"));
        assert!(amqp_routing_key_matches("a.#.d", "a.b.c.d"));
        assert!(!amqp_routing_key_matches("a.#.d", "a.b.c"));
    }

    #[test]
    fn match_amqp_trigger_wildcard() {
        let sop = Sop {
            triggers: vec![SopTrigger::Amqp {
                routing_key: "org.*.anitya.#".into(),
                condition: None,
            }],
            ..test_sop("anitya-sop", SopExecutionMode::Auto, SopPriority::Normal)
        };
        let engine = engine_with_sops(vec![sop]);
        let hit = engine.match_trigger(&amqp_event(
            "org.release-monitoring.anitya.project.version.update",
            "{}",
        ));
        assert_eq!(hit.len(), 1);
        let miss = engine.match_trigger(&amqp_event("org.release-monitoring.fedmsg.x", "{}"));
        assert!(miss.is_empty());
    }

    #[test]
    fn match_mqtt_trigger_exact() {
        let sop = Sop {
            triggers: vec![SopTrigger::Mqtt {
                topic: "plant/pump/pressure".into(),
                condition: None,
            }],
            ..test_sop(
                "pressure-sop",
                SopExecutionMode::Auto,
                SopPriority::Critical,
            )
        };
        let engine = engine_with_sops(vec![sop]);
        let matches = engine.match_trigger(&mqtt_event("plant/pump/pressure", "87.3"));
        assert_eq!(matches.len(), 1);
    }

    #[test]
    fn match_mqtt_wildcard_plus() {
        let sop = Sop {
            triggers: vec![SopTrigger::Mqtt {
                topic: "plant/+/pressure".into(),
                condition: None,
            }],
            ..test_sop("wildcard-sop", SopExecutionMode::Auto, SopPriority::Normal)
        };
        let engine = engine_with_sops(vec![sop]);
        assert_eq!(
            engine
                .match_trigger(&mqtt_event("plant/pump_3/pressure", "87"))
                .len(),
            1
        );
        assert!(
            engine
                .match_trigger(&mqtt_event("plant/pump_3/temperature", "50"))
                .is_empty()
        );
    }

    #[test]
    fn match_mqtt_wildcard_hash() {
        let sop = Sop {
            triggers: vec![SopTrigger::Mqtt {
                topic: "plant/#".into(),
                condition: None,
            }],
            ..test_sop("hash-sop", SopExecutionMode::Auto, SopPriority::Normal)
        };
        let engine = engine_with_sops(vec![sop]);
        assert_eq!(
            engine
                .match_trigger(&mqtt_event("plant/pump/pressure", "87"))
                .len(),
            1
        );
        assert_eq!(
            engine
                .match_trigger(&mqtt_event("plant/a/b/c/d", "x"))
                .len(),
            1
        );
    }

    #[test]
    fn mqtt_topic_matching_edge_cases() {
        assert!(mqtt_topic_matches("a/b/c", "a/b/c"));
        assert!(!mqtt_topic_matches("a/b/c", "a/b/d"));
        assert!(!mqtt_topic_matches("a/b/c", "a/b"));
        assert!(!mqtt_topic_matches("a/b", "a/b/c"));
        assert!(mqtt_topic_matches("+/+/+", "a/b/c"));
        assert!(!mqtt_topic_matches("+/+", "a/b/c"));
        assert!(mqtt_topic_matches("#", "a/b/c"));
        assert!(mqtt_topic_matches("a/#", "a/b/c"));
        assert!(!mqtt_topic_matches("b/#", "a/b/c"));
    }

    #[test]
    fn filesystem_path_matching_directories_and_globs() {
        assert!(filesystem_path_matches("/w/in", "/w/in"));
        assert!(filesystem_path_matches("/w/in", "/w/in/a.pdf"));
        assert!(filesystem_path_matches("/w/in/", "/w/in/sub/a.pdf"));
        assert!(!filesystem_path_matches("/w/in", "/w/inbox/a.pdf"));
        assert!(filesystem_path_matches("/w/in/*.pdf", "/w/in/a.pdf"));
        assert!(filesystem_path_matches("/w/in/**/*.pdf", "/w/in/sub/a.pdf"));
        assert!(!filesystem_path_matches("/w/in/*.pdf", "/w/in/a.txt"));
    }

    /// Watchers report Windows paths with `\`, so a directory trigger must
    /// treat it as a separator there, whichever separator the trigger uses.
    #[cfg(windows)]
    #[test]
    fn filesystem_path_matching_accepts_windows_separators() {
        assert!(filesystem_path_matches(r"C:\w\in", r"C:\w\in\a.pdf"));
        assert!(filesystem_path_matches(r"C:\w\in\", r"C:\w\in\sub\a.pdf"));
        assert!(filesystem_path_matches("C:/w/in", r"C:\w\in\a.pdf"));
        assert!(filesystem_path_matches(
            r"\\?\C:\w\in",
            r"\\?\C:\w\in\a.pdf"
        ));
        assert!(filesystem_path_matches(r"C:\w\in\*.pdf", r"C:\w\in\a.pdf"));
        assert!(!filesystem_path_matches(r"C:\w\in", r"C:\w\inbox\a.pdf"));
    }

    /// On Unix `\` is an ordinary filename character, not a separator.
    #[cfg(unix)]
    #[test]
    fn filesystem_path_matching_keeps_backslash_literal_on_unix() {
        assert!(!filesystem_path_matches("/w/in", r"/w/in\a.pdf"));
    }

    // ── Calendar trigger matching ─────────────────────

    fn calendar_event(topic: Option<&str>, calendar_source: &str, calendar_id: &str) -> SopEvent {
        let now = chrono::Utc::now();
        SopEvent {
            source: SopTriggerSource::Calendar,
            topic: topic.map(str::to_string),
            payload: Some(
                serde_json::json!({
                    "event_id": "evt-1",
                    "event_title": "Standup",
                    "expected_start": now,
                    "detected_at": now,
                    "calendar_source": calendar_source,
                    "calendar_id": calendar_id,
                })
                .to_string(),
            ),
            timestamp: now_iso8601(),
        }
    }

    #[test]
    fn calendar_trigger_matches_source_and_any_calendar_when_ids_empty() {
        let sop = Sop {
            triggers: vec![SopTrigger::Calendar {
                calendar_source: "microsoft365".into(),
                calendar_ids: Vec::new(),
                condition: None,
            }],
            ..test_sop("calendar-sop", SopExecutionMode::Auto, SopPriority::Normal)
        };
        let engine = engine_with_sops(vec![sop]);

        let matches = engine.match_trigger(&calendar_event(
            Some(CALENDAR_NO_SHOW_TOPIC),
            "microsoft365",
            "team",
        ));

        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].name, "calendar-sop");
    }

    #[test]
    fn calendar_trigger_filters_calendar_ids_and_source() {
        let sop = Sop {
            triggers: vec![SopTrigger::Calendar {
                calendar_source: "microsoft365".into(),
                calendar_ids: vec!["primary".into()],
                condition: None,
            }],
            ..test_sop("calendar-sop", SopExecutionMode::Auto, SopPriority::Normal)
        };
        let engine = engine_with_sops(vec![sop]);

        assert_eq!(
            engine
                .match_trigger(&calendar_event(
                    Some(CALENDAR_NO_SHOW_TOPIC),
                    "microsoft365",
                    "primary"
                ))
                .len(),
            1
        );
        assert!(
            engine
                .match_trigger(&calendar_event(
                    Some(CALENDAR_NO_SHOW_TOPIC),
                    "microsoft365",
                    "team"
                ))
                .is_empty()
        );
        assert!(
            engine
                .match_trigger(&calendar_event(
                    Some(CALENDAR_NO_SHOW_TOPIC),
                    "google",
                    "primary"
                ))
                .is_empty()
        );
    }

    #[test]
    fn calendar_trigger_requires_no_show_topic_and_valid_payload() {
        let sop = Sop {
            triggers: vec![SopTrigger::Calendar {
                calendar_source: "microsoft365".into(),
                calendar_ids: Vec::new(),
                condition: None,
            }],
            ..test_sop("calendar-sop", SopExecutionMode::Auto, SopPriority::Normal)
        };
        let engine = engine_with_sops(vec![sop]);

        assert!(
            engine
                .match_trigger(&calendar_event(
                    Some("calendar.updated"),
                    "microsoft365",
                    "primary"
                ))
                .is_empty()
        );

        let invalid_payload_event = SopEvent {
            source: SopTriggerSource::Calendar,
            topic: Some(CALENDAR_NO_SHOW_TOPIC.into()),
            payload: Some("not json".into()),
            timestamp: now_iso8601(),
        };
        assert!(engine.match_trigger(&invalid_payload_event).is_empty());

        let missing_payload_event = SopEvent {
            source: SopTriggerSource::Calendar,
            topic: Some(CALENDAR_NO_SHOW_TOPIC.into()),
            payload: None,
            timestamp: now_iso8601(),
        };
        assert!(engine.match_trigger(&missing_payload_event).is_empty());

        let malformed_payload_event = SopEvent {
            source: SopTriggerSource::Calendar,
            topic: Some(CALENDAR_NO_SHOW_TOPIC.into()),
            payload: Some(
                serde_json::json!({
                    "event_id": "evt-1",
                    "event_title": "Standup",
                    "expected_start": chrono::Utc::now(),
                    "detected_at": chrono::Utc::now(),
                    "calendar_source": "microsoft365",
                    "calendar_id": 17,
                })
                .to_string(),
            ),
            timestamp: now_iso8601(),
        };
        assert!(engine.match_trigger(&malformed_payload_event).is_empty());
    }

    // ── Webhook trigger matching ─────────────────────

    #[test]
    fn webhook_trigger_matches_exact_path() {
        let sop = Sop {
            triggers: vec![SopTrigger::Webhook {
                path: "/webhook".into(),
            }],
            ..test_sop("webhook-sop", SopExecutionMode::Auto, SopPriority::Normal)
        };
        let engine = engine_with_sops(vec![sop]);

        // Exact match — should match
        let event = SopEvent {
            source: SopTriggerSource::Webhook,
            topic: Some("/webhook".into()),
            payload: None,
            timestamp: now_iso8601(),
        };
        assert_eq!(engine.match_trigger(&event).len(), 1);
    }

    #[test]
    fn webhook_trigger_rejects_different_path() {
        let sop = Sop {
            triggers: vec![SopTrigger::Webhook {
                path: "/sop/deploy".into(),
            }],
            ..test_sop("deploy-sop", SopExecutionMode::Auto, SopPriority::Normal)
        };
        let engine = engine_with_sops(vec![sop]);

        // Path /webhook does NOT match /sop/deploy
        let event = SopEvent {
            source: SopTriggerSource::Webhook,
            topic: Some("/webhook".into()),
            payload: None,
            timestamp: now_iso8601(),
        };
        assert!(engine.match_trigger(&event).is_empty());

        // But /sop/deploy matches /sop/deploy
        let event = SopEvent {
            source: SopTriggerSource::Webhook,
            topic: Some("/sop/deploy".into()),
            payload: None,
            timestamp: now_iso8601(),
        };
        assert_eq!(engine.match_trigger(&event).len(), 1);
    }

    #[test]
    fn channel_trigger_matches_forge_topic_and_condition() {
        let sop = Sop {
            triggers: vec![SopTrigger::Channel {
                channel: "git".into(),
                alias: Some("main".into()),
                condition: Some("$.event_type == \"pull_request.opened\"".into()),
            }],
            ..test_sop("git-pr-sop", SopExecutionMode::Auto, SopPriority::Normal)
        };
        let engine = engine_with_sops(vec![sop]);

        let event = SopEvent {
            source: SopTriggerSource::Channel,
            topic: Some("git.main:pull_request.opened".into()),
            payload: Some(
                r#"{"event_type":"pull_request.opened","repo":"octo/repo","number":12}"#.into(),
            ),
            timestamp: now_iso8601(),
        };
        assert_eq!(engine.match_trigger(&event).len(), 1);

        let wrong_event_type = SopEvent {
            source: SopTriggerSource::Channel,
            topic: Some("git.main:issues.opened".into()),
            payload: Some(r#"{"event_type":"issues.opened","repo":"octo/repo"}"#.into()),
            timestamp: now_iso8601(),
        };
        assert!(engine.match_trigger(&wrong_event_type).is_empty());

        let wrong_alias = SopEvent {
            source: SopTriggerSource::Channel,
            topic: Some("git.staging:pull_request.opened".into()),
            payload: Some(r#"{"event_type":"pull_request.opened","repo":"octo/repo"}"#.into()),
            timestamp: now_iso8601(),
        };
        assert!(engine.match_trigger(&wrong_alias).is_empty());
    }

    // ── Cron trigger matching ─────────────────────────

    #[test]
    fn cron_trigger_matches_only_matching_expression() {
        let sop = Sop {
            triggers: vec![SopTrigger::Cron {
                expression: "0 */5 * * *".into(),
            }],
            ..test_sop("cron-sop", SopExecutionMode::Auto, SopPriority::Normal)
        };
        let engine = engine_with_sops(vec![sop]);

        // Matching expression
        let event = SopEvent {
            source: SopTriggerSource::Cron,
            topic: Some("0 */5 * * *".into()),
            payload: None,
            timestamp: now_iso8601(),
        };
        assert_eq!(engine.match_trigger(&event).len(), 1);

        // Different expression — should NOT match
        let event = SopEvent {
            source: SopTriggerSource::Cron,
            topic: Some("0 */10 * * *".into()),
            payload: None,
            timestamp: now_iso8601(),
        };
        assert!(engine.match_trigger(&event).is_empty());

        // No topic — should NOT match
        let event = SopEvent {
            source: SopTriggerSource::Cron,
            topic: None,
            payload: None,
            timestamp: now_iso8601(),
        };
        assert!(engine.match_trigger(&event).is_empty());
    }

    // ── Condition-based trigger matching ────────────────

    #[test]
    fn mqtt_condition_filters_by_payload() {
        let sop = Sop {
            triggers: vec![SopTrigger::Mqtt {
                topic: "sensors/pressure".into(),
                condition: Some("$.value > 85".into()),
            }],
            ..test_sop("cond-sop", SopExecutionMode::Auto, SopPriority::Critical)
        };
        let engine = engine_with_sops(vec![sop]);

        // Payload meets condition
        let matches = engine.match_trigger(&mqtt_event("sensors/pressure", r#"{"value": 90}"#));
        assert_eq!(matches.len(), 1);

        // Payload does not meet condition
        let matches = engine.match_trigger(&mqtt_event("sensors/pressure", r#"{"value": 50}"#));
        assert!(matches.is_empty());
    }

    #[test]
    fn mqtt_no_condition_matches_any_payload() {
        let sop = Sop {
            triggers: vec![SopTrigger::Mqtt {
                topic: "sensors/temp".into(),
                condition: None,
            }],
            ..test_sop("no-cond", SopExecutionMode::Auto, SopPriority::Normal)
        };
        let engine = engine_with_sops(vec![sop]);

        let matches = engine.match_trigger(&mqtt_event("sensors/temp", "anything"));
        assert_eq!(matches.len(), 1);
    }

    #[test]
    fn mqtt_condition_no_payload_fails_closed() {
        let sop = Sop {
            triggers: vec![SopTrigger::Mqtt {
                topic: "sensors/temp".into(),
                condition: Some("$.value > 0".into()),
            }],
            ..test_sop("no-payload", SopExecutionMode::Auto, SopPriority::Normal)
        };
        let engine = engine_with_sops(vec![sop]);

        // Event with no payload
        let event = SopEvent {
            source: SopTriggerSource::Mqtt,
            topic: Some("sensors/temp".into()),
            payload: None,
            timestamp: now_iso8601(),
        };
        assert!(engine.match_trigger(&event).is_empty());
    }

    #[test]
    fn peripheral_condition_filters_by_payload() {
        let sop = Sop {
            triggers: vec![SopTrigger::Peripheral {
                board: "nucleo".into(),
                signal: "pin_3".into(),
                condition: Some("> 0".into()),
            }],
            ..test_sop("periph-cond", SopExecutionMode::Auto, SopPriority::High)
        };
        let engine = engine_with_sops(vec![sop]);

        // Positive signal
        let event = SopEvent {
            source: SopTriggerSource::Peripheral,
            topic: Some("nucleo/pin_3".into()),
            payload: Some("1".into()),
            timestamp: now_iso8601(),
        };
        assert_eq!(engine.match_trigger(&event).len(), 1);

        // Zero signal — does not meet condition
        let event = SopEvent {
            source: SopTriggerSource::Peripheral,
            topic: Some("nucleo/pin_3".into()),
            payload: Some("0".into()),
            timestamp: now_iso8601(),
        };
        assert!(engine.match_trigger(&event).is_empty());
    }

    #[test]
    fn peripheral_no_condition_matches_any() {
        let sop = Sop {
            triggers: vec![SopTrigger::Peripheral {
                board: "rpi".into(),
                signal: "gpio_5".into(),
                condition: None,
            }],
            ..test_sop("periph-nocond", SopExecutionMode::Auto, SopPriority::Normal)
        };
        let engine = engine_with_sops(vec![sop]);

        let event = SopEvent {
            source: SopTriggerSource::Peripheral,
            topic: Some("rpi/gpio_5".into()),
            payload: Some("0".into()),
            timestamp: now_iso8601(),
        };
        assert_eq!(engine.match_trigger(&event).len(), 1);
    }

    // ── Run lifecycle ───────────────────────────────────

    #[test]
    fn start_run_returns_first_step() {
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action);
        assert!(run_id.starts_with("run-"));
        assert!(matches!(action, SopRunAction::ExecuteStep { .. }));
        assert_eq!(engine.active_runs().len(), 1);
    }

    #[test]
    fn managed_execute_step_witness_survives_step_advance_and_blocks_delete() {
        let mut config = zeroclaw_config::schema::Config::default();
        config.agents.insert(
            "alpha".to_string(),
            zeroclaw_config::schema::AliasedAgentConfig::default(),
        );
        let authority = crate::live_config_authority::LiveConfigAuthority::new(config);
        let mut engine = engine_with_sops(vec![test_sop(
            "witnessed",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )])
        .with_execution_capability(authority.execution_capability());

        let action = engine.start_run("witnessed", manual_event()).unwrap();
        let (run_id, witness) = match action {
            SopRunAction::ExecuteStep {
                run_id,
                execution_witness: Some(witness),
                ..
            } => (run_id, witness),
            other => panic!("expected witnessed ExecuteStep, got {other:?}"),
        };
        let admission = witness.admit("alpha").unwrap();
        assert_eq!(admission.alias(), "alpha");
        assert_eq!(admission.generation(), 0);

        let next = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Completed,
                    output: "done".to_string(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: Some("alpha".to_string()),
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();
        assert!(matches!(next, SopRunAction::ExecuteStep { .. }));
        assert!(matches!(
            authority.agent_lifecycle().begin_delete("alpha"),
            Err(crate::live_config_authority::AgentDeleteBlocker::ActiveTurns { .. })
        ));

        drop(next);
        drop(witness);
        drop(admission);
        assert!(authority.agent_lifecycle().begin_delete("alpha").is_ok());
    }

    #[test]
    fn run_notifier_publishes_on_admission() {
        let (tx, mut rx) = tokio::sync::broadcast::channel(8);
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )])
        .with_run_notifier(tx);
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action);
        let published = rx
            .try_recv()
            .expect("a summary must be published on admission");
        assert_eq!(published.run_id, run_id);
        assert_eq!(published.sop_name, "s1");
        assert!(published.active, "an admitted run is active");
    }

    #[test]
    fn run_notifier_absent_is_a_noop() {
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )]);
        assert!(engine.subscribe_run_changes().is_none());
        engine.start_run("s1", manual_event()).unwrap();
        assert_eq!(engine.active_runs().len(), 1);
    }

    #[test]
    fn start_run_unknown_sop_fails() {
        let mut engine = engine_with_sops(vec![]);
        assert!(engine.start_run("nonexistent", manual_event()).is_err());
    }

    /// A three-step SOP whose step 1 asks "out of scope?", step 2 is a
    /// conditional review part, and step 3 runs unless step 1 was yes.
    fn parts_sop() -> Sop {
        let mut sop = test_sop("parts", SopExecutionMode::Auto, SopPriority::Normal);
        sop.decision = Some(
            toml::from_str::<crate::sop::decision::SopDecisionSpec>("model = \"jev\"").unwrap(),
        );
        sop.steps[0].decide = Some("Out of scope?".into());
        sop.steps[1].decide = Some("Touches security?".into());
        let mut compose = sop.steps[1].clone();
        compose.number = 3;
        compose.title = "Compose".into();
        compose.decide = None;
        compose.unless_decided = Some(1);
        sop.steps.push(compose);
        sop
    }

    fn completed(step_number: u32, output: &str) -> SopStepResult {
        SopStepResult {
            step_number,
            status: SopStepStatus::Completed,
            output: output.into(),
            started_at: now_iso8601(),
            completed_at: Some(now_iso8601()),
            effective_agent: None,
            tool_calls: Vec::new(),
        }
    }

    #[test]
    fn decision_parts_skip_declined_steps_and_pass_input_through() {
        let mut engine = engine_with_sops(vec![parts_sop()]);
        let event = SopEvent {
            payload: Some(r#"{"pr":1}"#.into()),
            ..manual_event()
        };
        // Step 1 (out of scope) answered no: skipped. Step 2 (security) yes.
        let decisions = BTreeMap::from([(1, 0.1), (2, 0.9)]);
        let action = engine
            .start_run_with_mode("parts", event, None, decisions)
            .unwrap();
        let SopRunAction::ExecuteStep {
            run_id,
            step,
            context,
            ..
        } = action
        else {
            panic!("expected step 2 to execute, got {action:?}");
        };
        assert_eq!(step.number, 2);
        assert!(
            context.contains(r#""pr""#),
            "step 2 gets the trigger payload: {context}"
        );
        assert!(
            !context.contains("Previous:"),
            "a skip is not a previous result: {context}"
        );
        let run = &engine.active_runs()[&run_id];
        assert_eq!(run.step_results.len(), 1);
        assert_eq!(run.step_results[0].status, SopStepStatus::Skipped);
        assert!(run.step_results[0].output.contains("Out of scope?"));

        // Step 3 runs because step 1 was no, and reads step 2's output.
        let action = engine
            .advance_step(&run_id, completed(2, "review"))
            .unwrap();
        let SopRunAction::ExecuteStep { step, context, .. } = action else {
            panic!("expected step 3, got {action:?}");
        };
        assert_eq!(step.number, 3);
        assert!(
            context.contains("Previous: Step 2 completed — review"),
            "{context}"
        );
        let action = engine.advance_step(&run_id, completed(3, "done")).unwrap();
        assert!(matches!(action, SopRunAction::Completed { .. }));
    }

    #[test]
    fn unless_decided_skips_to_completion_when_the_named_step_was_yes() {
        let mut engine = engine_with_sops(vec![parts_sop()]);
        // Out of scope (yes) runs step 1; security no skips step 2; step 3 is
        // skipped by `unless_decided: 1`, and the run completes after step 1.
        let decisions = BTreeMap::from([(1, 0.8), (2, 0.2)]);
        let action = engine
            .start_run_with_mode("parts", manual_event(), None, decisions)
            .unwrap();
        let SopRunAction::ExecuteStep { run_id, step, .. } = action else {
            panic!("expected step 1, got {action:?}");
        };
        assert_eq!(step.number, 1);
        let action = engine.advance_step(&run_id, completed(1, "hold")).unwrap();
        assert!(
            matches!(action, SopRunAction::Completed { .. }),
            "{action:?}"
        );
        let run = &engine.finished_runs(Some("parts"))[0];
        let statuses: Vec<_> = run
            .step_results
            .iter()
            .map(|r| (r.step_number, r.status))
            .collect();
        assert_eq!(
            statuses,
            vec![
                (1, SopStepStatus::Completed),
                (2, SopStepStatus::Skipped),
                (3, SopStepStatus::Skipped),
            ]
        );
    }

    #[test]
    fn skip_reason_shortens_a_long_question() {
        let mut sop = parts_sop();
        sop.steps[0].decide = Some(format!("Scope check. {}", "context ".repeat(500)));
        let reason =
            decision_skip_reason(&sop, &sop.steps[0], &BTreeMap::from([(1, 0.1)])).unwrap();
        assert!(reason.chars().count() < 200, "{reason}");
        assert!(reason.contains("Scope check.") && reason.contains('…'));
    }

    #[test]
    fn decision_parts_without_an_answer_run() {
        let mut engine = engine_with_sops(vec![parts_sop()]);
        let action = engine
            .start_run_with_mode("parts", manual_event(), None, BTreeMap::new())
            .unwrap();
        let SopRunAction::ExecuteStep { step, .. } = action else {
            panic!("expected step 1, got {action:?}");
        };
        assert_eq!(step.number, 1);
    }

    #[test]
    fn when_conditions_can_read_decisions() {
        let run_data = RunData::default().with_decisions(&BTreeMap::from([(2, 0.75)]));
        assert_eq!(
            run_data.get_path("$.decisions.2"),
            Some(serde_json::json!(0.75))
        );
    }

    #[test]
    fn advance_step_to_completion() {
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        // Complete step 1
        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Completed,
                    output: "done".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();

        // Should get step 2
        assert!(matches!(action, SopRunAction::ExecuteStep { .. }));

        // Complete step 2
        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 2,
                    status: SopStepStatus::Completed,
                    output: "done".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();

        assert!(matches!(action, SopRunAction::Completed { .. }));
        assert!(engine.active_runs().is_empty());
        assert_eq!(engine.finished_runs(None).len(), 1);
    }

    #[test]
    fn step_failure_ends_run() {
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Failed,
                    output: "valve stuck".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();

        assert!(
            matches!(action, SopRunAction::Failed { ref reason, .. } if reason.contains("valve stuck"))
        );
        assert!(engine.active_runs().is_empty());
    }

    #[test]
    fn schema_input_failure_fails_run_before_first_action() {
        let mut sop = test_sop("schema-in", SopExecutionMode::Auto, SopPriority::Normal);
        sop.steps[0].schema = Some(StepSchema {
            input: Some(required_object_schema("ok")),
            output: None,
        });
        let mut engine = engine_with_sops(vec![sop]);
        let event = SopEvent {
            source: SopTriggerSource::Manual,
            topic: None,
            payload: Some("{}".into()),
            timestamp: now_iso8601(),
        };

        let action = engine.start_run("schema-in", event).unwrap();
        let run_id = extract_run_id(&action).to_string();

        assert!(
            matches!(action, SopRunAction::Failed { ref reason, .. } if reason.contains("input schema validation failed"))
        );
        let events = engine.run_events(&run_id).unwrap();
        assert!(events.iter().any(|event| {
            event.kind == "step_schema_reject"
                && event.payload["step"] == serde_json::json!(1)
                && event.payload["phase"] == serde_json::json!("input")
        }));
        assert!(engine.active_runs().is_empty());
        assert_eq!(engine.finished_runs(None)[0].status, SopRunStatus::Failed);
    }

    #[test]
    fn start_run_terminal_persist_failure_retains_run_and_claim() {
        let store = std::sync::Arc::new(FailingAppendStore {
            inner: InMemoryRunStore::new(),
            fail: std::sync::atomic::AtomicBool::new(false),
            fail_save: std::sync::atomic::AtomicBool::new(false),
            fail_finish: std::sync::atomic::AtomicBool::new(true),
        });
        let mut sop = test_sop(
            "schema-start-finish-fail",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        );
        sop.steps[0].schema = Some(StepSchema {
            input: Some(required_object_schema("ok")),
            output: None,
        });
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());

        let err = engine
            .start_run(
                "schema-start-finish-fail",
                SopEvent {
                    source: SopTriggerSource::Manual,
                    topic: None,
                    payload: Some("{}".into()),
                    timestamp: now_iso8601(),
                },
            )
            .expect_err("terminal persistence failure must reject start");

        assert!(err.is::<TerminalPersistenceRetained>());
        assert!(err.to_string().contains("injected finish failure"));
        let run_id = first_active_run_id(&engine);
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::Running,
            "failed terminal persistence must leave the start-path run active"
        );
        assert_eq!(
            store.claim_counts("schema-start-finish-fail").unwrap(),
            (1, 1),
            "failed terminal persistence must keep the admission claim"
        );
        assert!(
            engine.finished_runs(None).is_empty(),
            "the run must not move to terminal cache until terminal persistence succeeds"
        );
    }

    #[test]
    fn start_deterministic_terminal_persist_failure_retains_run_and_claim() {
        let store = std::sync::Arc::new(FailingAppendStore {
            inner: InMemoryRunStore::new(),
            fail: std::sync::atomic::AtomicBool::new(false),
            fail_save: std::sync::atomic::AtomicBool::new(false),
            fail_finish: std::sync::atomic::AtomicBool::new(true),
        });
        let mut sop = deterministic_sop_all_execute("det-schema-start-finish-fail");
        sop.steps[0].schema = Some(StepSchema {
            input: Some(required_object_schema("ok")),
            output: None,
        });
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());

        let err = engine
            .start_deterministic_run("det-schema-start-finish-fail", manual_event())
            .expect_err("terminal persistence failure must reject deterministic start");

        assert!(err.is::<TerminalPersistenceRetained>());
        assert!(err.to_string().contains("injected finish failure"));
        let run_id = first_active_run_id(&engine);
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::Running,
            "failed terminal persistence must leave the deterministic run active"
        );
        assert_eq!(
            store.claim_counts("det-schema-start-finish-fail").unwrap(),
            (1, 1),
            "failed terminal persistence must keep the deterministic admission claim"
        );
        assert!(
            engine.finished_runs(None).is_empty(),
            "the deterministic run must not move to terminal cache until persistence succeeds"
        );
    }

    #[test]
    fn schema_output_failure_fails_run_before_next_step() {
        let mut sop = test_sop("schema-out", SopExecutionMode::Auto, SopPriority::Normal);
        sop.steps[0].schema = Some(StepSchema {
            input: None,
            output: Some(required_object_schema("ok")),
        });
        let mut engine = engine_with_sops(vec![sop]);
        let action = engine.start_run("schema-out", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Completed,
                    output: "{}".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();

        assert!(
            matches!(action, SopRunAction::Failed { ref reason, .. } if reason.contains("output schema validation failed"))
        );
        let events = engine.run_events(&run_id).unwrap();
        assert!(events.iter().any(|event| {
            event.kind == "step_schema_reject"
                && event.payload["step"] == serde_json::json!(1)
                && event.payload["phase"] == serde_json::json!("output")
        }));
        assert!(engine.active_runs().is_empty());
        assert_eq!(engine.finished_runs(None)[0].status, SopRunStatus::Failed);
    }

    #[test]
    fn double_encoded_step_output_validates_and_pipes_as_declared_object() {
        let mut sop = test_sop(
            "schema-double-encoded-output",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        );
        sop.steps[0].schema = Some(StepSchema {
            input: None,
            output: Some(required_object_schema("ok")),
        });
        sop.steps[1].schema = Some(StepSchema {
            input: Some(required_object_schema("ok")),
            output: None,
        });
        let mut engine = engine_with_sops(vec![sop]);
        let action = engine
            .start_run("schema-double-encoded-output", manual_event())
            .unwrap();
        let run_id = extract_run_id(&action).to_string();

        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Completed,
                    output: serde_json::to_string(r#"{"ok":true}"#).unwrap(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();

        assert!(
            matches!(action, SopRunAction::ExecuteStep { ref step, .. } if step.number == 2),
            "the unwrapped object must satisfy step 1 output and step 2 input schemas"
        );
        assert_eq!(
            engine.active_runs()[&run_id].step_results[0].output,
            r#"{"ok":true}"#,
            "the record must hold the canonical object, not the escaped string"
        );
        assert_eq!(
            super::step_input_value(&engine.active_runs()[&run_id], 2),
            serde_json::json!({"ok": true}),
            "the next step must be piped the object, not a string"
        );
    }

    #[test]
    fn wrapped_step_output_validates_and_pipes_as_declared_object() {
        let mut sop = test_sop(
            "schema-wrapped-output",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        );
        sop.steps[0].schema = Some(StepSchema {
            input: None,
            output: Some(required_object_schema("ok")),
        });
        sop.steps[1].schema = Some(StepSchema {
            input: Some(required_object_schema("ok")),
            output: None,
        });
        let mut engine = engine_with_sops(vec![sop]);
        let action = engine
            .start_run("schema-wrapped-output", manual_event())
            .unwrap();
        let run_id = extract_run_id(&action).to_string();

        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Completed,
                    output: "Result:\n```json\n{\"ok\":true}\n```\nDone.".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();

        assert!(
            matches!(action, SopRunAction::ExecuteStep { ref step, .. } if step.number == 2),
            "the recovered object must satisfy step 1 output and step 2 input schemas"
        );
        assert_eq!(
            engine.active_runs()[&run_id].step_results[0].output,
            r#"{"ok":true}"#,
            "recovery is canonicalized once at the model-output boundary"
        );
    }

    #[test]
    fn prose_trigger_with_json_example_stays_raw_for_first_input_retry_and_replay() {
        let payload = "Review this example {\"ok\":true}, then follow the prose.";
        let mut sop = test_sop(
            "raw-trigger-json-example",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        );
        sop.steps[0].on_failure = StepFailure::Retry { max: 1 };
        let mut engine = engine_with_sops(vec![sop]);
        let action = engine
            .start_run(
                "raw-trigger-json-example",
                SopEvent {
                    source: SopTriggerSource::Manual,
                    topic: None,
                    payload: Some(payload.into()),
                    timestamp: now_iso8601(),
                },
            )
            .unwrap();
        let run_id = extract_run_id(&action).to_string();

        assert_eq!(
            step_input_value(&engine.active_runs()[&run_id], 1),
            Value::String(payload.into())
        );

        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Failed,
                    output: "try again".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();
        assert!(matches!(
            action,
            SopRunAction::ExecuteStep { ref step, .. } if step.number == 1
        ));

        let run = &engine.active_runs()[&run_id];
        assert_eq!(retry_input_value(run, 1), Value::String(payload.into()));
        assert_eq!(replay_input_for_step(run, 1), Value::String(payload.into()));
    }

    #[test]
    fn schema_enforcement_disabled_allows_invalid_output() {
        let mut sop = test_sop("schema-off", SopExecutionMode::Auto, SopPriority::Normal);
        sop.steps[0].schema = Some(StepSchema {
            input: None,
            output: Some(required_object_schema("ok")),
        });
        let config = SopConfig {
            step_schema_enforce: false,
            ..SopConfig::default()
        };
        let mut engine = engine_with_config_sops(config, vec![sop]);
        let action = engine.start_run("schema-off", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Completed,
                    output: "{}".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();

        assert!(matches!(action, SopRunAction::ExecuteStep { .. }));
        assert_eq!(engine.active_runs()[&run_id].current_step, 2);
    }

    #[test]
    fn explicit_next_routes_llm_run_over_linear_successor() {
        let mut sop = test_sop("route-next", SopExecutionMode::Auto, SopPriority::Normal);
        sop.steps.push(SopStep {
            number: 3,
            title: "Step three".into(),
            body: "Do step three".into(),
            ..SopStep::default()
        });
        sop.steps[0].routing.next = Some(3);
        let mut engine = engine_with_sops(vec![sop]);
        let action = engine.start_run("route-next", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Completed,
                    output: r#"{"ok":true}"#.into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();

        assert!(
            matches!(action, SopRunAction::ExecuteStep { ref step, .. } if step.number == 3),
            "explicit routing should select step 3 instead of the linear step 2"
        );
        let events = engine.run_events(&run_id).unwrap();
        assert!(events.iter().any(|event| {
            event.kind == "step_promoted"
                && event.payload["from_step"] == serde_json::json!(1)
                && event.payload["to_step"] == serde_json::json!(3)
        }));
        assert_eq!(engine.active_runs()[&run_id].current_step, 3);
    }

    #[test]
    fn failed_step_retries_until_policy_limit() {
        let mut sop = test_sop("route-retry", SopExecutionMode::Auto, SopPriority::Normal);
        sop.steps[0].on_failure = StepFailure::Retry { max: 2 };
        let mut engine = engine_with_sops(vec![sop]);
        let action = engine.start_run("route-retry", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Failed,
                    output: "first failure".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();

        assert!(
            matches!(action, SopRunAction::ExecuteStep { ref step, .. } if step.number == 1),
            "initial failed attempt should allow the first retry of step 1"
        );
        let events = engine.run_events(&run_id).unwrap();
        assert!(events.iter().any(|event| {
            event.kind == "step_retry" && event.payload["step"] == serde_json::json!(1)
        }));
        assert_eq!(engine.active_runs()[&run_id].current_step, 1);

        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Failed,
                    output: "second failure".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();

        assert!(
            matches!(action, SopRunAction::ExecuteStep { ref step, .. } if step.number == 1),
            "first failed retry should allow the second retry of step 1"
        );
        assert_eq!(engine.active_runs()[&run_id].current_step, 1);

        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Failed,
                    output: "third failure".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();

        assert!(
            matches!(action, SopRunAction::Failed { ref reason, .. } if reason.contains("retry limit"))
        );
        assert!(engine.active_runs().is_empty());
    }

    #[test]
    fn failed_step_goto_routes_to_compensating_step() {
        let mut sop = test_sop("route-goto", SopExecutionMode::Auto, SopPriority::Normal);
        sop.steps[0].on_failure = StepFailure::Goto { step: 2 };
        let mut engine = engine_with_sops(vec![sop]);
        let action = engine.start_run("route-goto", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Failed,
                    output: "needs compensation".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();

        assert!(matches!(action, SopRunAction::ExecuteStep { ref step, .. } if step.number == 2));
        assert_eq!(engine.active_runs()[&run_id].current_step, 2);
    }

    #[test]
    fn ineligible_routed_step_is_marked_skipped_and_pending() {
        let mut sop = test_sop("route-pending", SopExecutionMode::Auto, SopPriority::Normal);
        sop.steps[1].routing.depends_on = vec![42];
        let mut engine = engine_with_sops(vec![sop]);
        let action = engine.start_run("route-pending", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Completed,
                    output: r#"{"ok":true}"#.into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();

        assert!(
            matches!(action, SopRunAction::Pending { step: 2, ref reason, .. } if reason.contains("dependencies"))
        );
        let run = &engine.active_runs()[&run_id];
        assert_eq!(run.status, SopRunStatus::Pending);
        assert_eq!(run.current_step, 2);
        assert!(
            run.step_results
                .iter()
                .any(|result| result.step_number == 2 && result.status == SopStepStatus::Skipped)
        );
        let events = engine.run_events(&run_id).unwrap();
        assert!(events.iter().any(|event| {
            event.kind == "step_skipped"
                && event.payload["step"] == serde_json::json!(2)
                && event.payload["status"] == serde_json::json!("pending")
        }));
    }

    #[test]
    fn output_schema_failure_can_retry_through_on_failure_policy() {
        let mut sop = test_sop("schema-retry", SopExecutionMode::Auto, SopPriority::Normal);
        sop.steps[0].schema = Some(StepSchema {
            input: None,
            output: Some(required_object_schema("ok")),
        });
        sop.steps[0].on_failure = StepFailure::Retry { max: 2 };
        let mut engine = engine_with_sops(vec![sop]);
        let action = engine.start_run("schema-retry", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Completed,
                    output: "{}".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();

        assert!(
            matches!(action, SopRunAction::ExecuteStep { ref step, .. } if step.number == 1),
            "schema output failure should route through on_failure retry"
        );

        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Completed,
                    output: r#"{"ok":true}"#.into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();

        assert!(matches!(action, SopRunAction::ExecuteStep { ref step, .. } if step.number == 2));
    }

    fn completed_step_result(step_number: u32, output: &str) -> SopStepResult {
        SopStepResult {
            step_number,
            status: SopStepStatus::Completed,
            output: output.into(),
            started_at: now_iso8601(),
            completed_at: Some(now_iso8601()),
            effective_agent: None,
            tool_calls: Vec::new(),
        }
    }

    /// A late result for a step the run has already left (a duplicate driver,
    /// a stale engine copy) must not be validated or routed as if it belonged
    /// to the run's current step: that is how a promoted run got a schema
    /// rejection recorded against an earlier step and re-ran it.
    #[test]
    fn advance_step_rejects_result_for_a_step_the_run_has_left() {
        let mut sop = test_sop("stale-result", SopExecutionMode::Auto, SopPriority::Normal);
        sop.steps[1].schema = Some(StepSchema {
            input: None,
            output: Some(required_object_schema("ok")),
        });
        sop.steps[1].on_failure = StepFailure::Retry { max: 1 };
        let mut engine = engine_with_sops(vec![sop]);
        let action = engine.start_run("stale-result", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let action = engine
            .advance_step(&run_id, completed_step_result(1, "step one done"))
            .unwrap();
        assert!(matches!(action, SopRunAction::ExecuteStep { ref step, .. } if step.number == 2));
        let results_before = engine.active_runs()[&run_id].step_results.len();

        // A second copy of step 1 finishes late, with prose that would fail
        // step 2's object schema if it were mistaken for step 2's result.
        let err = engine
            .advance_step(&run_id, completed_step_result(1, "step one done again"))
            .unwrap_err();
        assert!(
            err.to_string().contains("on step 2") && err.to_string().contains("step 1"),
            "rejection should name both steps, got: {err}"
        );

        let run = &engine.active_runs()[&run_id];
        assert_eq!(run.current_step, 2, "the run must stay on its current step");
        assert_eq!(run.status, SopRunStatus::Running);
        assert_eq!(
            run.step_results.len(),
            results_before,
            "a refused result must not be recorded"
        );

        let events = engine.run_events(&run_id).unwrap();
        assert!(
            !events.iter().any(|e| e.kind == "step_schema_reject"),
            "the late result must not be schema-checked against step 2"
        );
        assert!(
            !events.iter().any(|e| e.kind == "step_retry"),
            "the late result must not trigger a retry of any step"
        );
        let stale = events
            .iter()
            .find(|e| e.kind == "step_result_stale")
            .expect("the refusal is recorded on the run's event trail");
        assert_eq!(stale.payload["step"], 1);
        assert_eq!(stale.payload["current_step"], 2);
    }

    #[test]
    fn advance_step_still_routes_a_result_for_the_current_step() {
        let sop = test_sop(
            "current-result",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        );
        let mut engine = engine_with_sops(vec![sop]);
        let action = engine.start_run("current-result", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let action = engine
            .advance_step(&run_id, completed_step_result(1, "one"))
            .unwrap();
        assert!(matches!(action, SopRunAction::ExecuteStep { ref step, .. } if step.number == 2));
        let action = engine
            .advance_step(&run_id, completed_step_result(2, "two"))
            .unwrap();
        assert!(matches!(action, SopRunAction::Completed { .. }));
        let finished = engine.finished_runs(None);
        assert_eq!(
            finished[0]
                .step_results
                .iter()
                .map(|r| r.step_number)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    /// `restore_runs` rehydrates runs the engine does not hold. A run it
    /// already holds is live state that the stored snapshot can only trail, so
    /// a repeated restore must not rewind it or drop its recorded results.
    #[test]
    fn restore_runs_does_not_rewind_a_live_run() {
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let sop = test_sop("live-run", SopExecutionMode::Auto, SopPriority::Normal);
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let action = engine.start_run("live-run", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        engine
            .advance_step(&run_id, completed_step_result(1, "one"))
            .unwrap();
        assert_eq!(engine.active_runs()[&run_id].current_step, 2);

        // A stale snapshot lands in the store with a newer revision, the way a
        // second engine over the same store would leave it.
        let mut stale = engine.active_runs()[&run_id].clone();
        stale.current_step = 1;
        stale.step_results.clear();
        let stored = store.load_run(&run_id).unwrap().expect("run persisted");
        let mut persisted = PersistedRun::new(stale, now_iso8601(), SopTriggerSource::Manual);
        persisted.revision = stored.revision + 1;
        store.save_run(&persisted).unwrap();

        engine.restore_runs();

        let run = &engine.active_runs()[&run_id];
        assert_eq!(run.current_step, 2, "restore must not rewind a live run");
        assert_eq!(
            run.step_results.len(),
            1,
            "restore must keep recorded results"
        );
    }

    /// The refusal a stale copy gets once it has adopted the stored record.
    fn is_stale_copy_refusal(err: &anyhow::Error) -> bool {
        err.to_string()
            .contains("adopted the stored record and did not apply the transition")
    }

    /// The refusal is rendered from the Fluent catalog with every argument
    /// filled in, so it follows the selected language.
    #[test]
    fn stale_copy_refusal_renders_from_the_catalog() {
        let status = SopRunStatus::CancelRequested.to_string();
        let refusal = StaleRunCopy {
            run_id: "run-7".into(),
            local_step: Some(1),
            seen_revision: Some(3),
            stored_revision: 5,
            stored_status: SopRunStatus::CancelRequested,
            stored_step: 2,
            finished_step: Some(completed_step_result(2, "private step output")),
        };
        assert!(!format!("{refusal:?}").contains("private step output"));
        let refusal = refusal.to_string();
        assert_eq!(
            refusal,
            crate::i18n::get_required_cli_string_with_args(
                "cli-sop-run-copy-stale",
                &[
                    ("run_id", "run-7"),
                    ("seen_revision", "3"),
                    ("stored_revision", "5"),
                    ("status", status.as_str()),
                    ("step", "2"),
                ],
            )
        );
        assert!(
            refusal.contains("run-7") && refusal.contains("3 -> 5") && !refusal.contains('{'),
            "got {refusal}"
        );
    }

    fn four_step_sop(name: &str) -> Sop {
        let mut sop = test_sop(name, SopExecutionMode::Auto, SopPriority::Normal);
        for number in 3..=4 {
            sop.steps.push(SopStep {
                number,
                title: format!("Step {number}"),
                body: format!("Do step {number}"),
                ..SopStep::default()
            });
        }
        sop
    }

    /// A run completes while a second engine over the same store still holds
    /// the copy it restored at step 1, and a result reaches that copy. The
    /// stale copy must not record it, promote the run, or write its older
    /// state over the terminal record, or the run goes back to `Running` and
    /// replays from step 2 with its recorded results replaced.
    fn assert_stale_copy_cannot_reopen_terminal_run(store: Arc<dyn SopRunStore>) {
        let sop = four_step_sop("replayed");
        let mut owner = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        let action = owner.start_run("replayed", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let mut stale = engine_with_sops(vec![sop]).with_store(store.clone());
        stale.restore_runs();
        assert_eq!(stale.active_runs()[&run_id].current_step, 1);

        for step in 1..=3 {
            owner
                .advance_step(&run_id, completed_step_result(step, "done"))
                .unwrap();
        }
        let action = owner
            .advance_step(&run_id, completed_step_result(4, "removed worktree"))
            .unwrap();
        assert!(matches!(action, SopRunAction::Completed { .. }));

        let replay = stale.advance_step(&run_id, completed_step_result(1, "removed worktree"));
        assert!(
            replay.as_ref().is_err_and(is_stale_copy_refusal),
            "a stale copy must not advance a finished run, got {replay:?}"
        );

        let stored = store.load_run(&run_id).unwrap().expect("run persisted");
        assert_eq!(
            stored.run.status,
            SopRunStatus::Completed,
            "the terminal record must stay terminal"
        );
        assert_eq!(
            stored
                .run
                .step_results
                .iter()
                .map(|r| r.step_number)
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4],
            "the recorded step results must not be replaced"
        );
        assert!(
            store
                .load_active_runs()
                .unwrap()
                .iter()
                .all(|r| r.run_id() != run_id),
            "a restart must not pick the finished run back up"
        );
        assert!(
            !stale.active_runs().contains_key(&run_id),
            "the stale engine must drop its copy"
        );
    }

    #[test]
    fn stale_copy_cannot_reopen_a_terminal_run_in_sqlite() {
        assert_stale_copy_cannot_reopen_terminal_run(Arc::new(
            super::super::store::SqliteRunStore::open_in_memory().unwrap(),
        ));
    }

    #[test]
    fn stale_copy_cannot_reopen_a_terminal_run_in_memory() {
        assert_stale_copy_cannot_reopen_terminal_run(Arc::new(InMemoryRunStore::new()));
    }

    /// Once the owner records step 2's output-schema rejection, a copy that
    /// never saw it must not promote the run past step 2 or replace the
    /// recorded rejection with its own result.
    #[test]
    fn stale_copy_cannot_promote_past_a_recorded_schema_rejection() {
        let store: Arc<dyn SopRunStore> =
            Arc::new(super::super::store::SqliteRunStore::open_in_memory().unwrap());
        let mut sop = four_step_sop("late-reject");
        sop.steps[1].schema = Some(StepSchema {
            input: None,
            output: Some(required_object_schema("ok")),
        });
        sop.steps[1].on_failure = StepFailure::Retry { max: 1 };
        let mut owner = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        let action = owner.start_run("late-reject", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        owner
            .advance_step(&run_id, completed_step_result(1, "one"))
            .unwrap();

        let mut stale = engine_with_sops(vec![sop]).with_store(store.clone());
        stale.restore_runs();
        assert_eq!(stale.active_runs()[&run_id].current_step, 2);

        let action = owner
            .advance_step(&run_id, completed_step_result(2, "prose, not an object"))
            .unwrap();
        assert!(
            matches!(action, SopRunAction::ExecuteStep { ref step, .. } if step.number == 2),
            "the rejected step is retried, got {action:?}"
        );

        let promoted = stale.advance_step(&run_id, completed_step_result(2, r#"{"ok":true}"#));
        assert!(
            promoted.as_ref().is_err_and(is_stale_copy_refusal),
            "a stale copy must not promote the run, got {promoted:?}"
        );

        let stored = store.load_run(&run_id).unwrap().expect("run persisted");
        assert_eq!(
            stored.run.current_step, 2,
            "the run stays on the rejected step"
        );
        assert_eq!(
            stored
                .run
                .step_results
                .iter()
                .map(|r| (r.step_number, r.status))
                .collect::<Vec<_>>(),
            vec![(1, SopStepStatus::Completed), (2, SopStepStatus::Failed)],
            "the recorded rejection must survive"
        );
        let events = owner.run_events(&run_id).unwrap();
        assert!(
            !events
                .iter()
                .any(|e| e.kind == "step_promoted" && e.payload["from_step"] == 2),
            "no step may be promoted past the rejected step"
        );
    }

    /// A gate decision on a copy of a run that another writer has since
    /// finished is refused, and the copy is replaced by the stored record, so
    /// the engine stops holding a gate that no longer exists instead of
    /// refusing every later decision on it.
    #[test]
    fn stale_copy_of_a_finished_run_cannot_resolve_its_old_gate() {
        let store: Arc<dyn SopRunStore> =
            Arc::new(super::super::store::SqliteRunStore::open_in_memory().unwrap());
        let mut sop = test_sop("stale-gate", SopExecutionMode::Auto, SopPriority::Normal);
        sop.steps[1].requires_confirmation = true;
        let mut owner = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        let action = owner.start_run("stale-gate", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        let action = owner
            .advance_step(&run_id, completed_step_result(1, "one"))
            .unwrap();
        assert!(matches!(action, SopRunAction::WaitApproval { .. }));

        let mut stale = engine_with_sops(vec![sop]).with_store(store.clone());
        stale.restore_runs();
        assert_eq!(
            stale.active_runs()[&run_id].status,
            SopRunStatus::WaitingApproval
        );

        approve_gate_cli(&mut owner, &run_id);
        let action = owner
            .advance_step(&run_id, completed_step_result(2, "two"))
            .unwrap();
        assert!(matches!(action, SopRunAction::Completed { .. }));

        let decided = stale.resolve_via_broker(
            &run_id,
            ApprovalDecision::Approve,
            ApprovalPrincipal::cli(None),
        );
        assert!(
            decided.as_ref().is_err_and(is_stale_copy_refusal),
            "a stale copy must not resolve a finished run's gate, got {decided:?}"
        );
        assert!(
            !stale.active_runs().contains_key(&run_id),
            "the stale engine must drop its parked copy"
        );
        assert_eq!(
            stale.get_run(&run_id).map(|r| r.status),
            Some(SopRunStatus::Completed)
        );
        assert_eq!(
            store.load_run(&run_id).unwrap().unwrap().run.status,
            SopRunStatus::Completed
        );
    }

    /// A stale engine's write is stamped from the revision it last saw, so the
    /// store's revision guard refuses it rather than letting the older copy
    /// overwrite the record. Exercises the stamp alone, with no pre-check.
    #[test]
    fn stale_copy_write_is_refused_by_its_revision() {
        let store: Arc<dyn SopRunStore> =
            Arc::new(super::super::store::SqliteRunStore::open_in_memory().unwrap());
        let sop = four_step_sop("stale-write");
        let mut owner = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        let action = owner.start_run("stale-write", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        let mut stale = engine_with_sops(vec![sop]).with_store(store.clone());
        stale.restore_runs();
        owner
            .advance_step(&run_id, completed_step_result(1, "one"))
            .unwrap();
        let before = store.load_run(&run_id).unwrap().unwrap();

        assert!(
            !stale.persist_active_checked(&run_id),
            "the stale copy's write must be refused"
        );
        let after = store.load_run(&run_id).unwrap().unwrap();
        assert_eq!(after.revision, before.revision, "the write must be refused");
        assert_eq!(after.run.current_step, 2);
        assert_eq!(after.run.step_results.len(), 1);
    }

    /// Delegates to another store, except that the next `load_run` after it is
    /// armed returns an older record. The engine's pre-check then passes, so
    /// only the write-time refusal can stop a stale copy.
    struct LaggingLoadStore {
        inner: Arc<dyn SopRunStore>,
        lagged: parking_lot::Mutex<Option<PersistedRun>>,
    }
    impl SopRunStore for LaggingLoadStore {
        fn save_run(&self, r: &PersistedRun) -> Result<(), StoreError> {
            self.inner.save_run(r)
        }
        fn save_run_with_event(
            &self,
            r: &PersistedRun,
            e: &SopEventRecord,
        ) -> Result<u64, StoreError> {
            self.inner.save_run_with_event(r, e)
        }
        fn finish_run(&self, id: &str, t: &PersistedRun) -> Result<(), StoreError> {
            self.inner.finish_run(id, t)
        }
        fn finish_run_with_event(
            &self,
            id: &str,
            t: &PersistedRun,
            e: &SopEventRecord,
        ) -> Result<u64, StoreError> {
            self.inner.finish_run_with_event(id, t, e)
        }
        fn load_active_runs(&self) -> Result<Vec<PersistedRun>, StoreError> {
            self.inner.load_active_runs()
        }
        fn load_terminal_runs(&self, limit: usize) -> Result<Vec<PersistedRun>, StoreError> {
            self.inner.load_terminal_runs(limit)
        }
        fn load_run(&self, id: &str) -> Result<Option<PersistedRun>, StoreError> {
            if let Some(older) = self.lagged.lock().take() {
                return Ok(Some(older));
            }
            self.inner.load_run(id)
        }
        fn last_terminal_completed_at(&self, s: &str) -> Result<Option<String>, StoreError> {
            self.inner.last_terminal_completed_at(s)
        }
        fn try_claim_run(
            &self,
            id: &str,
            s: &str,
            p: usize,
            g: usize,
        ) -> Result<Option<ClaimToken>, StoreError> {
            self.inner.try_claim_run(id, s, p, g)
        }
        fn renew_claim_for_restore(&self, id: &str, s: &str) -> Result<ClaimToken, StoreError> {
            self.inner.renew_claim_for_restore(id, s)
        }
        fn claim_counts(&self, s: &str) -> Result<(usize, usize), StoreError> {
            self.inner.claim_counts(s)
        }
        fn heartbeat_claim(&self, t: &ClaimToken) -> Result<(), StoreError> {
            self.inner.heartbeat_claim(t)
        }
        fn release_claim(&self, t: &ClaimToken) -> Result<(), StoreError> {
            self.inner.release_claim(t)
        }
        fn expired_claims(&self, n: &str) -> Result<Vec<ClaimToken>, StoreError> {
            self.inner.expired_claims(n)
        }
        fn append_event(&self, e: &SopEventRecord) -> Result<u64, StoreError> {
            self.inner.append_event(e)
        }
        fn list_events(&self, id: &str) -> Result<Vec<SopEventRecord>, StoreError> {
            self.inner.list_events(id)
        }
        fn save_proposal(&self, p: &ProposalRecord) -> Result<(), StoreError> {
            self.inner.save_proposal(p)
        }
        fn load_proposal(&self, id: &str) -> Result<Option<ProposalRecord>, StoreError> {
            self.inner.load_proposal(id)
        }
        fn list_proposals(
            &self,
            s: Option<ProposalStatus>,
        ) -> Result<Vec<ProposalRecord>, StoreError> {
            self.inner.list_proposals(s)
        }
        fn prune(&self, p: &RetentionPolicy) -> Result<usize, StoreError> {
            self.inner.prune(p)
        }
        fn health_check(&self) -> bool {
            self.inner.health_check()
        }
        fn backend(&self) -> &'static str {
            "lagging-load-test"
        }
    }

    /// Another writer lands between the pre-check and the write. The persist
    /// that would hand out the next step is refused, so no `ExecuteStep`
    /// comes out of the stale copy and the stored record is untouched.
    #[test]
    fn stale_copy_is_refused_at_the_dispatch_write() {
        let inner: Arc<dyn SopRunStore> =
            Arc::new(super::super::store::SqliteRunStore::open_in_memory().unwrap());
        let lagging = Arc::new(LaggingLoadStore {
            inner: inner.clone(),
            lagged: parking_lot::Mutex::new(None),
        });
        let sop = four_step_sop("late-write");
        let mut owner = engine_with_sops(vec![sop.clone()]).with_store(inner.clone());
        let action = owner.start_run("late-write", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        let mut stale = engine_with_sops(vec![sop]).with_store(lagging.clone());
        stale.restore_runs();
        let seen = inner.load_run(&run_id).unwrap().unwrap();
        owner
            .advance_step(&run_id, completed_step_result(1, "one"))
            .unwrap();
        let before = inner.load_run(&run_id).unwrap().unwrap();
        *lagging.lagged.lock() = Some(seen);

        let err = stale
            .advance_step(&run_id, completed_step_result(1, "one again"))
            .unwrap_err();
        assert!(is_stale_copy_refusal(&err), "got {err}");
        let after = inner.load_run(&run_id).unwrap().unwrap();
        assert_eq!(after.revision, before.revision, "the write must be refused");
        assert_eq!(after.run.step_results[0].output, "one");
        assert_eq!(
            stale.active_runs()[&run_id].current_step,
            2,
            "the stale engine adopts the stored record"
        );
    }

    /// Wait until the wall clock is early in a second, so that the writes made
    /// right after it carry the same second-precision timestamp.
    fn wait_for_the_start_of_a_second() {
        while std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_millis()
            > 50
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Two engines hold the same copy of a run, and the same result for its
    /// current step reaches both within one second. Both pass the stale check
    /// before either writes (the second engine's check is served the record
    /// both started from), so both stamp the same next revision. Building
    /// identical state from the same revision must not let the second write
    /// through as a retry of the first, or both engines hand out the next step
    /// and its side effects run twice.
    fn assert_matching_writes_dispatch_the_next_step_once(store: Arc<dyn SopRunStore>) {
        let sop = four_step_sop("matching-writes");
        let mut first = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        let action = first.start_run("matching-writes", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        let lagging = Arc::new(LaggingLoadStore {
            inner: store.clone(),
            lagged: parking_lot::Mutex::new(None),
        });
        let mut second = engine_with_sops(vec![sop]).with_store(lagging.clone());
        second.restore_runs();
        let seen = store.load_run(&run_id).unwrap().unwrap();

        let result = completed_step_result(1, "one");
        wait_for_the_start_of_a_second();
        let a = first.advance_step(&run_id, result.clone());
        *lagging.lagged.lock() = Some(seen.clone());
        let b = second.advance_step(&run_id, result);

        let dispatched = [&a, &b]
            .into_iter()
            .filter(|action| {
                matches!(action, Ok(SopRunAction::ExecuteStep { step, .. }) if step.number == 2)
            })
            .count();
        assert_eq!(
            dispatched, 1,
            "step 2 must be handed out once, got {a:?} and {b:?}"
        );
        assert!(
            b.as_ref().is_err_and(is_stale_copy_refusal),
            "the second write must be refused, got {b:?}"
        );
        let stored = store.load_run(&run_id).unwrap().unwrap();
        assert_eq!(stored.revision, seen.revision + 1);
        assert_eq!(stored.run.current_step, 2);
        assert_eq!(stored.run.step_results.len(), 1);
        assert_eq!(
            second.active_runs()[&run_id].current_step,
            2,
            "the refused engine adopts the stored record"
        );
    }

    #[test]
    fn matching_writes_dispatch_the_next_step_once_in_sqlite() {
        assert_matching_writes_dispatch_the_next_step_once(Arc::new(
            super::super::store::SqliteRunStore::open_in_memory().unwrap(),
        ));
    }

    #[test]
    fn matching_writes_dispatch_the_next_step_once_in_memory() {
        assert_matching_writes_dispatch_the_next_step_once(Arc::new(InMemoryRunStore::new()));
    }

    /// The same race over two connections to one database file, the way a
    /// CLI process and the daemon share `runs.db`.
    #[test]
    fn matching_writes_dispatch_the_next_step_once_across_connections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runs.db");
        let sop = four_step_sop("matching-files");
        let first_store: Arc<dyn SopRunStore> =
            Arc::new(super::super::store::SqliteRunStore::open(&path).unwrap());
        let second_store = Arc::new(LaggingLoadStore {
            inner: Arc::new(super::super::store::SqliteRunStore::open(&path).unwrap()),
            lagged: parking_lot::Mutex::new(None),
        });
        let mut first = engine_with_sops(vec![sop.clone()]).with_store(first_store.clone());
        let action = first.start_run("matching-files", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        let mut second = engine_with_sops(vec![sop]).with_store(second_store.clone());
        second.restore_runs();
        let seen = first_store.load_run(&run_id).unwrap().unwrap();

        let result = completed_step_result(1, "one");
        wait_for_the_start_of_a_second();
        let a = first.advance_step(&run_id, result.clone());
        *second_store.lagged.lock() = Some(seen);
        let b = second.advance_step(&run_id, result);

        assert!(
            matches!(a, Ok(SopRunAction::ExecuteStep { ref step, .. }) if step.number == 2),
            "got {a:?}"
        );
        assert!(
            b.as_ref().is_err_and(is_stale_copy_refusal),
            "the second write must be refused, got {b:?}"
        );
        assert_eq!(
            first_store
                .load_run(&run_id)
                .unwrap()
                .unwrap()
                .run
                .step_results
                .len(),
            1
        );
    }

    /// The same race at the final step: the second engine's terminal write is
    /// a competing completion, not a retry of the first, so only one engine
    /// completes the run and the other adopts the stored terminal record.
    #[test]
    fn matching_final_writes_complete_the_run_once() {
        let store: Arc<dyn SopRunStore> =
            Arc::new(super::super::store::SqliteRunStore::open_in_memory().unwrap());
        let sop = test_sop(
            "matching-final",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        );
        let mut first = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        let action = first.start_run("matching-final", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        first
            .advance_step(&run_id, completed_step_result(1, "one"))
            .unwrap();
        let lagging = Arc::new(LaggingLoadStore {
            inner: store.clone(),
            lagged: parking_lot::Mutex::new(None),
        });
        let mut second = engine_with_sops(vec![sop]).with_store(lagging.clone());
        second.restore_runs();
        let seen = store.load_run(&run_id).unwrap().unwrap();

        let result = completed_step_result(2, "two");
        wait_for_the_start_of_a_second();
        let a = first.advance_step(&run_id, result.clone());
        *lagging.lagged.lock() = Some(seen);
        let b = second.advance_step(&run_id, result);

        assert!(matches!(a, Ok(SopRunAction::Completed { .. })), "got {a:?}");
        assert!(
            b.as_ref().is_err_and(is_stale_copy_refusal),
            "the second completion must be refused, got {b:?}"
        );
        assert!(!second.active_runs().contains_key(&run_id));
        assert_eq!(
            second.get_run(&run_id).map(|run| run.status),
            Some(SopRunStatus::Completed)
        );
    }

    /// A cancel requested through another engine lands after the final
    /// step's result passed the driver's stale check, so the run's terminal
    /// write is refused. The driver adopts the stored request and finishes
    /// the cancellation, instead of exiting with the run claimed and `Running`
    /// in its copy and nobody left to finish it.
    #[test]
    fn remote_cancel_after_the_final_step_check_is_finished_by_the_driver() {
        let inner: Arc<dyn SopRunStore> =
            Arc::new(super::super::store::SqliteRunStore::open_in_memory().unwrap());
        let lagging = Arc::new(LaggingLoadStore {
            inner: inner.clone(),
            lagged: parking_lot::Mutex::new(None),
        });
        let sop = test_sop("cancel-final", SopExecutionMode::Auto, SopPriority::Normal);
        let mut owner = engine_with_sops(vec![sop.clone()]).with_store(lagging.clone());
        let action = owner.start_run("cancel-final", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        owner
            .advance_step(&run_id, completed_step_result(1, "one"))
            .unwrap();
        let seen = inner.load_run(&run_id).unwrap().unwrap();
        let mut other = engine_with_sops(vec![sop]).with_store(inner.clone());
        other.restore_runs();
        assert_eq!(
            other
                .cancel_run_idempotent(&run_id, None, Some("gateway:operator".into()))
                .unwrap(),
            Some(CancelOutcome::Requested)
        );
        *lagging.lagged.lock() = Some(seen);

        let action = owner.advance_step(&run_id, completed_step_result(2, "two"));
        assert!(
            matches!(action, Ok(SopRunAction::Cancelled { .. })),
            "got {action:?}"
        );
        let stored = inner.load_run(&run_id).unwrap().unwrap();
        assert_eq!(stored.run.status, SopRunStatus::Cancelled);
        assert_eq!(
            stored
                .run
                .step_results
                .iter()
                .map(|result| (result.step_number, result.output.as_str()))
                .collect::<Vec<_>>(),
            vec![(1, "one"), (2, "two")],
        );
        assert_eq!(inner.claim_counts("cancel-final").unwrap(), (0, 0));
        assert!(!owner.active_runs().contains_key(&run_id));
    }

    /// The same race at a step that hands out the next one: the refused
    /// dispatch write adopts the stored request, and the driver finishes the
    /// cancellation there instead of only refusing.
    #[test]
    fn remote_cancel_after_a_step_check_is_finished_at_the_dispatch_write() {
        let inner: Arc<dyn SopRunStore> =
            Arc::new(super::super::store::SqliteRunStore::open_in_memory().unwrap());
        let lagging = Arc::new(LaggingLoadStore {
            inner: inner.clone(),
            lagged: parking_lot::Mutex::new(None),
        });
        let sop = four_step_sop("cancel-dispatch");
        let mut owner = engine_with_sops(vec![sop.clone()]).with_store(lagging.clone());
        let action = owner.start_run("cancel-dispatch", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        let seen = inner.load_run(&run_id).unwrap().unwrap();
        let mut other = engine_with_sops(vec![sop]).with_store(inner.clone());
        other.restore_runs();
        assert_eq!(
            other
                .cancel_run_idempotent(&run_id, None, Some("gateway:operator".into()))
                .unwrap(),
            Some(CancelOutcome::Requested)
        );
        *lagging.lagged.lock() = Some(seen);

        let action = owner.advance_step(&run_id, completed_step_result(1, "one"));
        assert!(
            matches!(action, Ok(SopRunAction::Cancelled { .. })),
            "got {action:?}"
        );
        let stored = inner.load_run(&run_id).unwrap().unwrap();
        assert_eq!(stored.run.status, SopRunStatus::Cancelled);
        assert_eq!(
            stored
                .run
                .step_results
                .iter()
                .map(|result| (result.step_number, result.output.as_str()))
                .collect::<Vec<_>>(),
            vec![(1, "one")],
        );
        assert_eq!(inner.claim_counts("cancel-dispatch").unwrap(), (0, 0));
        assert!(!owner.active_runs().contains_key(&run_id));
    }

    #[test]
    fn remote_cancel_after_another_visit_to_the_same_step_preserves_the_stored_result() {
        for already_recorded in [false, true] {
            let store: Arc<dyn SopRunStore> =
                Arc::new(super::super::store::SqliteRunStore::open_in_memory().unwrap());
            let lagging = Arc::new(LaggingLoadStore {
                inner: store.clone(),
                lagged: parking_lot::Mutex::new(None),
            });
            let sop = four_step_sop("cancel-later-visit");
            let mut stale = engine_with_sops(vec![sop.clone()]).with_store(lagging.clone());
            let action = stale
                .start_run("cancel-later-visit", manual_event())
                .unwrap();
            let run_id = extract_run_id(&action).to_string();
            let seen = store.load_run(&run_id).unwrap().unwrap();
            let mut revisited = seen.clone();
            // A later attempt is on the same step number after another writer changed the row.
            revisited.revision += 1;
            revisited.run.revision += 1;
            if already_recorded {
                revisited
                    .run
                    .step_results
                    .push(completed_step_result(1, "stored result"));
            }
            store.save_run(&revisited).unwrap();
            let mut owner = engine_with_sops(vec![sop]).with_store(store.clone());
            owner.restore_runs();
            owner
                .cancel_run_idempotent(&run_id, None, Some("gateway:operator".into()))
                .unwrap();
            *lagging.lagged.lock() = Some(seen);

            let action = stale
                .advance_step(&run_id, completed_step_result(1, "late result"))
                .unwrap();
            assert!(matches!(action, SopRunAction::Cancelled { .. }));
            let terminal = store.load_run(&run_id).unwrap().unwrap();
            let expected = if already_recorded {
                vec!["stored result"]
            } else {
                vec![]
            };
            assert_eq!(
                terminal
                    .run
                    .step_results
                    .iter()
                    .map(|result| result.output.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }

    /// Another engine finished the run after the final step's check passed.
    /// The refused terminal write adopts the stored terminal record, so this
    /// engine stops holding a `Running` copy of a finished run.
    #[test]
    fn terminal_write_refused_by_a_finished_run_adopts_its_record() {
        let inner: Arc<dyn SopRunStore> =
            Arc::new(super::super::store::SqliteRunStore::open_in_memory().unwrap());
        let lagging = Arc::new(LaggingLoadStore {
            inner: inner.clone(),
            lagged: parking_lot::Mutex::new(None),
        });
        let sop = test_sop(
            "finished-elsewhere",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        );
        let mut owner = engine_with_sops(vec![sop.clone()]).with_store(lagging.clone());
        let action = owner
            .start_run("finished-elsewhere", manual_event())
            .unwrap();
        let run_id = extract_run_id(&action).to_string();
        owner
            .advance_step(&run_id, completed_step_result(1, "one"))
            .unwrap();
        let seen = inner.load_run(&run_id).unwrap().unwrap();
        let mut other = engine_with_sops(vec![sop]).with_store(inner.clone());
        other.restore_runs();
        let done = other
            .advance_step(&run_id, completed_step_result(2, "two, elsewhere"))
            .unwrap();
        assert!(matches!(done, SopRunAction::Completed { .. }));
        *lagging.lagged.lock() = Some(seen);

        let action = owner.advance_step(&run_id, completed_step_result(2, "two"));
        assert!(
            action.as_ref().is_err_and(is_stale_copy_refusal),
            "got {action:?}"
        );
        let stored = inner.load_run(&run_id).unwrap().unwrap();
        assert_eq!(stored.run.status, SopRunStatus::Completed);
        assert_eq!(stored.run.step_results[1].output, "two, elsewhere");
        assert!(!owner.active_runs().contains_key(&run_id));
        assert_eq!(
            owner.get_run(&run_id).map(|run| run.status),
            Some(SopRunStatus::Completed)
        );
    }

    /// The stale check cannot read the stored record (here a damaged row). The
    /// step result is refused rather than treated as current, so nothing is
    /// recorded or handed out and the stored row is left as it was.
    #[test]
    fn unreadable_stored_record_fails_the_stale_check_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runs.db");
        let store: Arc<dyn SopRunStore> =
            Arc::new(super::super::store::SqliteRunStore::open(&path).unwrap());
        let sop = four_step_sop("unreadable");
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let action = engine.start_run("unreadable", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        let damage = rusqlite::Connection::open(&path).unwrap();
        damage
            .execute(
                "UPDATE sop_runs SET json = 'not a run' WHERE run_id = ?1",
                rusqlite::params![run_id],
            )
            .unwrap();
        let row = |conn: &rusqlite::Connection| -> (i64, String) {
            conn.query_row(
                "SELECT revision, json FROM sop_runs WHERE run_id = ?1",
                rusqlite::params![run_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        let before = row(&damage);

        let advanced = engine.advance_step(&run_id, completed_step_result(1, "one"));
        assert!(advanced.is_err(), "got {advanced:?}");
        assert_eq!(row(&damage), before, "the stored row must be untouched");
        let run = &engine.active_runs()[&run_id];
        assert_eq!(run.current_step, 1);
        assert!(
            run.step_results.is_empty(),
            "the result must not be recorded"
        );
    }

    /// A gate the owner already resolved must not time out from a stale
    /// engine's copy. The sweep adopts the stored record and skips the run.
    #[test]
    fn approval_timeout_skips_a_gate_another_engine_resolved() {
        let store: Arc<dyn SopRunStore> =
            Arc::new(super::super::store::SqliteRunStore::open_in_memory().unwrap());
        let mut sop = test_sop("stale-timeout", SopExecutionMode::Auto, SopPriority::Normal);
        sop.steps[1].requires_confirmation = true;
        let mut owner = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        let action = owner.start_run("stale-timeout", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        let action = owner
            .advance_step(&run_id, completed_step_result(1, "one"))
            .unwrap();
        assert!(matches!(action, SopRunAction::WaitApproval { .. }));

        let mut stale = engine_with_config_sops(
            SopConfig {
                approval_timeout_secs: 1,
                approval_timeout_action: zeroclaw_config::schema::ApprovalTimeoutAction::Cancel,
                ..SopConfig::default()
            },
            vec![sop],
        )
        .with_store(store.clone());
        stale.restore_runs();
        stale.active_runs.get_mut(&run_id).unwrap().waiting_since =
            Some("2020-01-01T00:00:00Z".into());
        approve_gate_cli(&mut owner, &run_id);
        let before = store.load_run(&run_id).unwrap().unwrap();
        assert_eq!(before.run.status, SopRunStatus::Running);

        let actions = stale.check_approval_timeouts();
        assert!(actions.is_empty(), "got {actions:?}");
        let after = store.load_run(&run_id).unwrap().unwrap();
        assert_eq!(after.revision, before.revision);
        assert_eq!(after.run.status, SopRunStatus::Running);
        assert_eq!(
            stale.active_runs()[&run_id].status,
            SopRunStatus::Running,
            "the sweep adopts the stored record"
        );
        let events = store.list_events(&run_id).unwrap();
        assert!(!events.iter().any(|e| e.kind == "gate_timed_out"));
        assert!(
            !events.iter().any(|e| e.kind == "run_copy_stale"),
            "skipping a gate that was already resolved is not a refusal"
        );
    }

    /// The order first reported: another engine promotes the run past step 2,
    /// then the owner's late step-2 result arrives. The owner must not record a
    /// rejection for, or retry, a step the stored run has already left.
    #[test]
    fn late_result_on_a_stale_copy_is_not_rejected_or_retried() {
        let store: Arc<dyn SopRunStore> =
            Arc::new(super::super::store::SqliteRunStore::open_in_memory().unwrap());
        let mut sop = four_step_sop("promoted-first");
        sop.steps[1].schema = Some(StepSchema {
            input: None,
            output: Some(required_object_schema("ok")),
        });
        sop.steps[1].on_failure = StepFailure::Retry { max: 1 };
        let mut owner = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        let action = owner.start_run("promoted-first", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        owner
            .advance_step(&run_id, completed_step_result(1, "one"))
            .unwrap();

        let mut other = engine_with_sops(vec![sop]).with_store(store.clone());
        other.restore_runs();
        let action = other
            .advance_step(&run_id, completed_step_result(2, r#"{"ok":true}"#))
            .unwrap();
        assert!(matches!(action, SopRunAction::ExecuteStep { ref step, .. } if step.number == 3));

        let err = owner
            .advance_step(&run_id, completed_step_result(2, "prose, not an object"))
            .unwrap_err();
        assert!(is_stale_copy_refusal(&err), "got {err}");
        let events = store.list_events(&run_id).unwrap();
        assert!(!events.iter().any(|e| e.kind == "step_schema_reject"));
        assert!(!events.iter().any(|e| e.kind == "step_retry"));
        let stored = store.load_run(&run_id).unwrap().unwrap();
        assert_eq!(stored.run.current_step, 3);
        assert_eq!(
            stored
                .run
                .step_results
                .iter()
                .map(|r| (r.step_number, r.status))
                .collect::<Vec<_>>(),
            vec![(1, SopStepStatus::Completed), (2, SopStepStatus::Completed)]
        );
        assert_eq!(owner.active_runs()[&run_id].current_step, 3);
    }

    #[test]
    fn operator_pause_does_not_bypass_a_fresh_approval() {
        let sop = test_sop(
            "approved",
            SopExecutionMode::Supervised,
            SopPriority::Normal,
        );
        let mut engine = engine_with_sops(vec![sop]);
        let first = engine.start_run("approved", manual_event()).unwrap();
        let id = extract_run_id(&first);
        assert!(matches!(
            approve_gate_cli(&mut engine, id),
            SopRunAction::ExecuteStep { .. }
        ));
        engine.request_pause(id, None).unwrap();
        assert!(engine.before_driver_step(id).unwrap().is_some());
        assert!(matches!(
            engine.resume_operator_pause(id, None).unwrap(),
            SopRunAction::WaitApproval { .. }
        ));
        assert_eq!(engine.exec_counts("approved"), (0, 0));
        assert_eq!(
            engine.get_run(id).unwrap().status,
            SopRunStatus::WaitingApproval
        );
    }

    #[test]
    fn operator_pause_preserves_retry_input() {
        let mut sop = deterministic_sop_all_execute("retry");
        sop.steps[1].on_failure = StepFailure::Retry { max: 1 };
        let mut engine = engine_with_sops(vec![sop]);
        let first = engine.start_run("retry", manual_event()).unwrap();
        let id = extract_run_id(&first);
        let input = serde_json::json!({"source": "original"});
        engine
            .advance_deterministic_step(id, input.clone(), None)
            .unwrap();
        engine.request_pause(id, None).unwrap();
        let failed = SopStepResult {
            status: SopStepStatus::Failed,
            ..completed(2, "transient failure")
        };
        assert!(matches!(
            engine.advance_step(id, failed).unwrap(),
            SopRunAction::Pending { step: 2, .. }
        ));
        assert!(matches!(engine.resume_operator_pause(id,None).unwrap(),
            SopRunAction::DeterministicStep {step, input: actual,..} if step.number == 2 && actual == input));
    }

    #[test]
    fn operator_pause_restore_observes_a_live_driver() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("live.db");
        let open = || {
            let sop = test_sop("live", SopExecutionMode::Auto, SopPriority::Normal);
            engine_with_sops(vec![sop])
                .with_store(Arc::new(crate::sop::SqliteRunStore::open(&db).unwrap()))
        };
        let mut driver = open();
        let first = driver.start_run("live", manual_event()).unwrap();
        let id = extract_run_id(&first);
        driver.request_pause(id, None).unwrap();
        let mut observer = open();
        observer.restore_runs();
        observer.run_maintenance_tick();
        assert_eq!(
            observer.get_run(id).unwrap().status,
            SopRunStatus::PauseRequested
        );
        assert_eq!(driver.store.claim_counts("live").unwrap(), (1, 1));
        assert!(matches!(
            driver.advance_step(id, completed(1, "once")).unwrap(),
            SopRunAction::Pending { step: 2, .. }
        ));
        observer.run_maintenance_tick();
        let run = driver.store.load_run(id).unwrap().unwrap().run;
        assert_eq!(run.status, SopRunStatus::PausedByOperator);
        assert_eq!(run.step_results.len(), 1);
        assert_eq!(driver.store.claim_counts("live").unwrap(), (0, 0));
    }

    #[test]
    fn operator_pause_sqlite_restore_waits_for_lease_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("restore.db");
        let store = Arc::new(crate::sop::SqliteRunStore::open(&db).unwrap());
        let sop = test_sop("lost", SopExecutionMode::Auto, SopPriority::Normal);
        let mut driver = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        let first = driver.start_run("lost", manual_event()).unwrap();
        let id = extract_run_id(&first);
        driver.request_pause(id, None).unwrap();
        drop(driver);
        let mut observer = engine_with_sops(vec![sop]).with_store(store.clone());
        observer.restore_runs();
        assert_eq!(store.claim_counts("lost").unwrap(), (1, 1));
        let revision = store.load_run(id).unwrap().unwrap().revision;
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute(
                "UPDATE sop_claims SET lease_expires='2000-01-01T00:00:00Z' WHERE run_id=?1",
                [id],
            )
            .unwrap();
        assert!(
            !store
                .try_claim_abandoned_pause(id, "lost", revision + 1)
                .unwrap()
        );
        observer.run_maintenance_tick();
        observer.run_maintenance_tick();
        assert_eq!(
            store.load_run(id).unwrap().unwrap().run.status,
            SopRunStatus::Failed
        );
        assert_eq!(store.claim_counts("lost").unwrap(), (0, 0));
        assert_eq!(
            store
                .list_events(id)
                .unwrap()
                .iter()
                .filter(|e| e.kind == "run_pause_request_lost")
                .count(),
            1
        );
    }

    #[test]
    fn operator_pause_then_cancel_during_dispatch_keeps_the_result() {
        let inner = Arc::new(crate::sop::SqliteRunStore::open_in_memory().unwrap());
        let lagging = Arc::new(LaggingLoadStore {
            inner: inner.clone(),
            lagged: parking_lot::Mutex::new(None),
        });
        let sop = test_sop("race", SopExecutionMode::Auto, SopPriority::Normal);
        let mut driver = engine_with_sops(vec![sop.clone()]).with_store(lagging.clone());
        let first = driver.start_run("race", manual_event()).unwrap();
        let id = extract_run_id(&first);
        let mut other = engine_with_sops(vec![sop]).with_store(inner.clone());
        other.restore_runs();
        *lagging.lagged.lock() = inner.load_run(id).unwrap();
        other.request_pause(id, None).unwrap();
        other.cancel_run_idempotent(id, None, None).unwrap();
        driver.advance_step(id, completed(1, "once")).unwrap();
        let stored = inner.load_run(id).unwrap().unwrap().run;
        assert_eq!(stored.status, SopRunStatus::Cancelled);
        assert_eq!(stored.step_results.len(), 1);
        assert_eq!(stored.step_results[0].output, "once");
        assert_eq!(inner.claim_counts("race").unwrap(), (0, 0));
    }

    #[test]
    fn operator_pause_arriving_during_dispatch_preserves_the_completed_result() {
        let inner = Arc::new(crate::sop::SqliteRunStore::open_in_memory().unwrap());
        let lagging = Arc::new(LaggingLoadStore {
            inner: inner.clone(),
            lagged: parking_lot::Mutex::new(None),
        });
        let sop = test_sop("race", SopExecutionMode::Auto, SopPriority::Normal);
        let mut driver = engine_with_sops(vec![sop.clone()]).with_store(lagging.clone());
        let first = driver.start_run("race", manual_event()).unwrap();
        let id = extract_run_id(&first);
        let mut other = engine_with_sops(vec![sop]).with_store(inner.clone());
        other.restore_runs();
        // The driver saw Running, but the pause won the next revision.
        *lagging.lagged.lock() = inner.load_run(id).unwrap();
        other.request_pause(id, None).unwrap();
        let stop = driver.advance_step(id, completed(1, "once")).unwrap();
        assert!(matches!(stop, SopRunAction::Pending { step: 2, .. }));
        let stored = inner.load_run(id).unwrap().unwrap().run;
        assert_eq!(stored.status, SopRunStatus::PausedByOperator);
        assert_eq!(stored.step_results.len(), 1);
        assert_eq!(stored.step_results[0].output, "once");
        assert_eq!(inner.claim_counts("race").unwrap(), (0, 0));
    }

    #[test]
    fn operator_pause_between_capabilities_returns_the_unstarted_action() {
        let mut engine = engine_with_sops(vec![deterministic_sop_all_execute("det")]);
        let first = engine.start_run("det", manual_event()).unwrap();
        let id = extract_run_id(&first).to_owned();
        engine.request_pause(&id, None).unwrap();
        let stop = engine
            .advance_headless_deterministic_step(&id, first)
            .unwrap();
        assert!(matches!(stop, SopRunAction::Pending { step: 1, .. }));
        let run = engine.get_run(&id).unwrap();
        assert_eq!(run.status, SopRunStatus::PausedByOperator);
        assert!(run.step_results.is_empty());
        assert!(matches!(
            engine.resume_operator_pause(&id, None).unwrap(),
            SopRunAction::DeterministicStep { step, .. } if step.number == 1
        ));
    }

    #[test]
    fn operator_pause_restarts_at_next_step_and_obeys_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("runs.db");
        let open = || {
            let store = Arc::new(crate::sop::SqliteRunStore::open(&db).unwrap());
            let mut sop = test_sop("pause", SopExecutionMode::Auto, SopPriority::Normal);
            sop.max_pending_approvals = 1;
            engine_with_sops(vec![sop]).with_store(store)
        };
        let mut engine = open();
        let first = engine.start_run("pause", manual_event()).unwrap();
        let id = extract_run_id(&first);
        engine.request_pause(id, Some("operator".into())).unwrap();
        engine.request_pause(id, None).unwrap();
        assert_eq!(
            engine.run_summaries(None)[0].status,
            SopRunStatus::PauseRequested
        );
        assert_eq!(engine.store.claim_counts("pause").unwrap(), (1, 1));
        assert!(engine.resume_operator_pause(id, None).is_err());
        assert!(matches!(
            engine.advance_step(id, completed(1, "once")).unwrap(),
            SopRunAction::Pending { step: 2, .. }
        ));
        assert_eq!(engine.store.claim_counts("pause").unwrap(), (0, 0));
        drop(engine);

        let mut engine = open();
        engine.restore_runs();
        let run = engine.get_run(id).unwrap();
        assert_eq!(run.status, SopRunStatus::PausedByOperator);
        assert_eq!(run.current_step, 2);
        assert_eq!(engine.store.claim_counts("pause").unwrap(), (0, 0));
        assert_eq!(engine.pending_count_for_sop("pause"), 0);
        assert!(engine.approve_step(id).is_err());
        assert!(engine.advance_step(id, completed(2, "bypass")).is_err());
        let blocker = engine.start_run("pause", manual_event()).unwrap();
        let error = engine.resume_operator_pause(id, None).unwrap_err();
        assert!(err_is_resume_at_capacity(&error));
        assert_eq!(
            engine.get_run(id).unwrap().status,
            SopRunStatus::PausedByOperator
        );
        engine.cancel_run(extract_run_id(&blocker)).unwrap();
        let next = engine
            .resume_operator_pause(id, Some("operator".into()))
            .unwrap();
        assert!(matches!(next, SopRunAction::ExecuteStep {step, ..} if step.number == 2));
        assert!(engine.resume_operator_pause(id, None).is_err());
        assert_eq!(engine.store.claim_counts("pause").unwrap(), (1, 1));
        assert!(matches!(
            engine.advance_step(id, completed(2, "done")).unwrap(),
            SopRunAction::Completed { .. }
        ));
        assert_eq!(engine.get_run(id).unwrap().step_results.len(), 2);
        assert_eq!(engine.store.claim_counts("pause").unwrap(), (0, 0));
        let events = engine.run_events(id).unwrap();
        for kind in [
            "run_pause_requested",
            "run_paused_by_operator",
            "run_resumed_by_operator",
        ] {
            assert_eq!(events.iter().filter(|ev| ev.kind == kind).count(), 1);
        }
    }

    #[test]
    fn operator_pause_reservation_cannot_follow_a_later_pause() {
        let store = Arc::new(FailingSaveLeasedStore::healthy());
        let sop = test_sop("later", SopExecutionMode::Auto, SopPriority::Normal);
        let mut driver = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        let first = driver.start_run("later", manual_event()).unwrap();
        let id = extract_run_id(&first);
        driver.request_pause(id, None).unwrap();
        let revision = store.load_run(id).unwrap().unwrap().revision;
        store.expire_claim_now(id);
        assert!(
            store
                .try_claim_abandoned_pause(id, "later", revision)
                .unwrap()
        );
        driver.advance_step(id, completed(1, "once")).unwrap();
        driver.resume_operator_pause(id, None).unwrap();
        driver.request_pause(id, None).unwrap();
        let mut observer = engine_with_sops(vec![sop]).with_store(store.clone());
        observer.restore_runs();
        assert_eq!(
            observer
                .settle_orphaned_run(id, OrphanedRunSettlement::AbandonedPause { revision })
                .unwrap(),
            None
        );
        observer.run_maintenance_tick();
        let run = store.load_run(id).unwrap().unwrap().run;
        assert_eq!(run.status, SopRunStatus::PauseRequested);
        assert_eq!(run.current_step, 2);
        assert_eq!(store.claim_counts("later").unwrap(), (1, 1));
        assert!(!observer.has_pending_orphan_settlement(id));
    }

    #[test]
    fn operator_pause_abandoned_retry_cannot_finish_a_resumed_run() {
        let store = Arc::new(FailingSaveLeasedStore::healthy());
        let sop = test_sop("late", SopExecutionMode::Auto, SopPriority::Normal);
        let mut driver = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        let first = driver.start_run("late", manual_event()).unwrap();
        let id = extract_run_id(&first);
        driver.request_pause(id, None).unwrap();
        store.expire_claim_now(id);
        store
            .fail_finish
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut observer = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        observer.restore_runs();
        assert!(observer.has_pending_orphan_settlement(id));
        store
            .fail_finish
            .store(false, std::sync::atomic::Ordering::SeqCst);
        // The delayed driver parks after recovery reserved the original
        // revision. A fresh driver now owns the very same run ID.
        driver.advance_step(id, completed(1, "once")).unwrap();
        driver.resume_operator_pause(id, None).unwrap();
        let mut replacement = engine_with_sops(vec![sop]).with_store(store.clone());
        replacement.adopt_orphaned_run_settlement_queue(observer.orphaned_run_settlement_queue());
        replacement.restore_runs();
        replacement.run_maintenance_tick();
        assert!(!observer.has_pending_orphan_settlement(id));
        let run = store.load_run(id).unwrap().unwrap().run;
        assert_eq!(run.status, SopRunStatus::Running);
        assert_eq!(run.current_step, 2);
        assert_eq!(store.claim_counts("late").unwrap(), (1, 1));
        assert!(
            !store
                .list_events(id)
                .unwrap()
                .iter()
                .any(|e| e.kind == "run_pause_request_lost")
        );
        assert!(matches!(
            driver.advance_step(id, completed(2, "done")).unwrap(),
            SopRunAction::Completed { .. }
        ));
    }

    #[test]
    fn operator_pause_never_turns_lost_work_into_a_resumable_step() {
        let store = Arc::new(FailingSaveLeasedStore::healthy());
        let sop = test_sop("lost", SopExecutionMode::Auto, SopPriority::Normal);
        let mut owner = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        let first = owner.start_run("lost", manual_event()).unwrap();
        let id = extract_run_id(&first);
        owner.request_pause(id, None).unwrap();
        drop(owner);
        let mut restarted = engine_with_sops(vec![sop]).with_store(store.clone());
        restarted.restore_runs();
        assert!(!restarted.has_pending_orphan_settlement(id));
        store.expire_claim_now(id);
        store
            .fail_finish
            .store(true, std::sync::atomic::Ordering::SeqCst);
        restarted.run_maintenance_tick();
        assert!(restarted.has_pending_orphan_settlement(id));
        assert!(restarted.resume_operator_pause(id, None).is_err());
        store
            .fail_finish
            .store(false, std::sync::atomic::Ordering::SeqCst);
        restarted.run_maintenance_tick();
        assert_eq!(
            store.load_run(id).unwrap().unwrap().run.status,
            SopRunStatus::Failed
        );
        assert_eq!(store.claim_counts("lost").unwrap(), (0, 0));
        assert!(
            restarted
                .run_events(id)
                .unwrap()
                .iter()
                .any(|e| e.kind == "run_pause_request_lost")
        );
    }

    #[test]
    fn operator_pause_failed_writes_retain_only_the_right_claim() {
        let store = Arc::new(FailingSaveLeasedStore::healthy());
        let sop = test_sop("pause", SopExecutionMode::Auto, SopPriority::Normal);
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let first = engine.start_run("pause", manual_event()).unwrap();
        let id = extract_run_id(&first);
        store.fail_next_save();
        assert!(engine.request_pause(id, None).is_err());
        assert_eq!(engine.get_run(id).unwrap().status, SopRunStatus::Running);
        engine.request_pause(id, None).unwrap();
        store.fail_next_save();
        engine.advance_step(id, completed(1, "once")).unwrap();
        assert!(engine.is_park_persist_pending(id));
        assert!(
            !engine
                .run_events(id)
                .unwrap()
                .iter()
                .any(|e| e.kind == "run_paused_by_operator")
        );
        assert_eq!(
            store.load_run(id).unwrap().unwrap().run.status,
            SopRunStatus::PauseRequested
        );
        assert!(engine.resume_operator_pause(id, None).is_err());
        store.expire_claim_now(id);
        store.fail_next_save();
        engine.run_maintenance_tick();
        assert_eq!(store.claim_counts("pause").unwrap(), (1, 1));
        engine.run_maintenance_tick();
        assert_eq!(store.claim_counts("pause").unwrap(), (0, 0));
        assert!(!engine.is_park_persist_pending(id));
        assert_eq!(
            engine
                .run_events(id)
                .unwrap()
                .iter()
                .filter(|e| e.kind == "run_paused_by_operator")
                .count(),
            1
        );
        store.fail_next_save();
        assert!(engine.resume_operator_pause(id, None).is_err());
        assert_eq!(
            engine.get_run(id).unwrap().status,
            SopRunStatus::PausedByOperator
        );
        assert_eq!(store.claim_counts("pause").unwrap(), (0, 0));
        assert!(engine.resume_operator_pause(id, None).is_ok());
    }

    #[test]
    fn operator_pause_retry_yields_to_remote_cancellation() {
        let store = Arc::new(FailingSaveLeasedStore::healthy());
        let sop = test_sop("pause", SopExecutionMode::Auto, SopPriority::Normal);
        let mut driver = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        let first = driver.start_run("pause", manual_event()).unwrap();
        let id = extract_run_id(&first);
        let mut other = engine_with_sops(vec![sop]).with_store(store.clone());
        other.restore_runs();
        driver.request_pause(id, None).unwrap();
        store.fail_next_save();
        driver.advance_step(id, completed(1, "done")).unwrap();
        assert!(driver.is_park_persist_pending(id));
        other.cancel_run_idempotent(id, None, None).unwrap();
        driver.run_maintenance_tick();
        let run = store.load_run(id).unwrap().unwrap().run;
        assert_eq!(run.status, SopRunStatus::Cancelled);
        assert_eq!(run.step_results.len(), 1);
        assert_eq!(store.claim_counts("pause").unwrap(), (0, 0));
    }

    #[test]
    fn operator_pause_yields_to_cancellation_and_authored_gates() {
        let mut sop = test_sop("pause", SopExecutionMode::Auto, SopPriority::Normal);
        let mut engine = engine_with_sops(vec![sop.clone()]);
        let first = engine.start_run("pause", manual_event()).unwrap();
        let id = extract_run_id(&first);
        engine.request_pause(id, None).unwrap();
        assert_eq!(
            engine.cancel_run_idempotent(id, None, None).unwrap(),
            Some(CancelOutcome::Requested)
        );
        assert!(engine.request_pause(id, None).is_err());
        assert!(matches!(
            engine.advance_step(id, completed(1, "ok")).unwrap(),
            SopRunAction::Cancelled { .. }
        ));

        let first = engine.start_run("pause", manual_event()).unwrap();
        let id = extract_run_id(&first);
        engine.request_pause(id, None).unwrap();
        engine.advance_step(id, completed(1, "ok")).unwrap();
        assert_eq!(
            engine.cancel_run_idempotent(id, None, None).unwrap(),
            Some(CancelOutcome::Cancelled)
        );
        assert!(engine.resume_operator_pause(id, None).is_err());

        sop.steps[1].requires_confirmation = true;
        for (sop, expected) in [
            (sop, SopRunStatus::WaitingApproval),
            (deterministic_sop("pause"), SopRunStatus::PausedCheckpoint),
        ] {
            let mut engine = engine_with_sops(vec![sop]);
            let first = engine.start_run("pause", manual_event()).unwrap();
            let id = extract_run_id(&first);
            engine.request_pause(id, None).unwrap();
            engine.advance_step(id, completed(1, "ok")).unwrap();
            assert_eq!(engine.get_run(id).unwrap().status, expected);
            assert!(engine.request_pause(id, None).is_err());
            assert!(engine.resume_operator_pause(id, None).is_err());
            engine.cancel_run(id).unwrap();
        }
    }

    #[test]
    fn operator_pause_preserves_deterministic_input_and_guards_direct_advance() {
        let sop = deterministic_sop_all_execute("det");
        let mut engine = engine_with_sops(vec![sop]);
        let first = engine.start_run("det", manual_event()).unwrap();
        let id = extract_run_id(&first);
        engine.request_pause(id, None).unwrap();
        let input = serde_json::json!({"count": 7});
        let stop = engine
            .advance_deterministic_step(id, input.clone(), None)
            .unwrap();
        assert!(matches!(stop, SopRunAction::Pending { step: 2, .. }));
        assert!(
            engine
                .advance_deterministic_step(id, Value::Null, None)
                .is_err()
        );
        let next = engine.resume_operator_pause(id, None).unwrap();
        assert!(
            matches!(next, SopRunAction::DeterministicStep {input: actual, step, ..} if actual == input && step.number == 2)
        );
        engine.request_pause(id, None).unwrap();
        assert!(matches!(
            engine.advance_step(id, completed(2, "done")).unwrap(),
            SopRunAction::Completed { .. }
        ));
    }

    #[test]
    fn operator_pause_requester_does_not_keep_a_lost_driver_alive() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("driver.db");
        let open = || {
            let sop = test_sop("remote", SopExecutionMode::Auto, SopPriority::Normal);
            engine_with_sops(vec![sop])
                .with_store(Arc::new(crate::sop::SqliteRunStore::open(&db).unwrap()))
        };
        let mut driver = open();
        let first = driver.start_run("remote", manual_event()).unwrap();
        let id = extract_run_id(&first);
        let mut requester = open();
        requester.restore_runs();
        let conn = rusqlite::Connection::open(&db).unwrap();
        let expiry = || {
            conn.query_row(
                "SELECT lease_expires FROM sop_claims WHERE run_id=?1",
                [id],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
        };
        let set_expiry = |value: &str| {
            assert_eq!(
                conn.execute(
                    "UPDATE sop_claims SET lease_expires=?1 WHERE run_id=?2",
                    [value, id]
                )
                .unwrap(),
                1
            );
        };
        set_expiry("2099-01-01T00:00:00Z");
        requester.request_pause(id, None).unwrap();
        requester.run_maintenance_tick();
        assert_eq!(expiry(), "2099-01-01T00:00:00Z");
        driver.run_maintenance_tick();
        assert_ne!(expiry(), "2099-01-01T00:00:00Z");
        assert_eq!(requester.store.claim_counts("remote").unwrap(), (1, 1));
        drop(driver);
        set_expiry("2000-01-01T00:00:00Z");
        requester.run_maintenance_tick();
        requester.run_maintenance_tick();
        let stored = requester.store.load_run(id).unwrap().unwrap();
        assert_eq!(stored.run.status, SopRunStatus::Failed);
        assert!(stored.run.step_results.is_empty());
        assert_eq!(requester.store.claim_counts("remote").unwrap(), (0, 0));
        assert_eq!(
            requester
                .run_events(id)
                .unwrap()
                .iter()
                .filter(|e| e.kind == "run_pause_request_lost")
                .count(),
            1
        );
        requester.start_run("remote", manual_event()).unwrap();
    }

    #[tokio::test]
    async fn operator_pause_after_turn_drops_queued_action() {
        assert_lost_inline_turn(false, false).await;
    }

    #[tokio::test]
    async fn operator_pause_after_turn_drops_live_step() {
        assert_lost_inline_turn(true, false).await;
    }

    #[tokio::test]
    async fn operator_pause_adopted_while_inline_turn_is_live() {
        assert_lost_inline_turn(true, true).await;
    }

    async fn assert_lost_inline_turn(in_flight: bool, remote_pause: bool) {
        use crate::ports::sop::{
            LiveSopDirective, drain_live_actions, new_live_action_queue, scope_live_action_queue,
        };
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("turn.db");
        let sop = test_sop("turn", SopExecutionMode::Auto, SopPriority::Normal);
        let store = Arc::new(crate::sop::SqliteRunStore::open(&db).unwrap());
        let engine = Arc::new(std::sync::Mutex::new(
            engine_with_sops(vec![sop.clone()]).with_store(store.clone()),
        ));
        let queue = new_live_action_queue();
        let id = scope_live_action_queue(queue.clone(), async {
            let action = engine
                .lock()
                .unwrap()
                .start_run("turn", manual_event())
                .unwrap();
            crate::sop::executor::enqueue_live_action(engine.clone(), None, &action);
            extract_run_id(&action).to_owned()
        })
        .await;
        let conn = rusqlite::Connection::open(&db).unwrap();
        let expire = || {
            let sql = "UPDATE sop_claims SET lease_expires='2000-01-01T00:00:00Z' WHERE run_id=?1";
            assert_eq!(conn.execute(sql, [&id]).unwrap(), 1);
        };
        assert_eq!(queue.lock().unwrap().len(), 1);
        if in_flight {
            let action = drain_live_actions(&queue).pop().unwrap();
            let port = crate::sop::default_sop_runtime_port();
            let LiveSopDirective::ExecuteStep(live) =
                port.poll_live_action(action, None, &mut 0).unwrap()
            else {
                panic!("expected an inline step");
            };
            if remote_pause {
                let mut requester = engine_with_sops(vec![sop]).with_store(store.clone());
                requester.restore_runs();
                requester.request_pause(&id, None).unwrap();
                let mut driver = engine.lock().unwrap();
                let stale = driver.request_pause(&id, None).unwrap_err();
                assert!(err_is_stale_run_copy(&stale));
                expire();
                driver.run_maintenance_tick();
                requester.run_maintenance_tick();
                assert_eq!(store.claim_counts("turn").unwrap(), (1, 1));
            }
            drop(live);
        }
        // End the turn before drain or while it owns the live continuation.
        drop(queue);
        let mut driver = engine.lock().unwrap();
        driver.request_pause(&id, None).unwrap();
        expire();
        driver.run_maintenance_tick();
        driver.run_maintenance_tick();
        let run = store.load_run(&id).unwrap().unwrap().run;
        assert_eq!(run.status, SopRunStatus::Failed);
        assert!(run.step_results.is_empty());
        assert_eq!(store.claim_counts("turn").unwrap(), (0, 0));
        assert_eq!(
            driver
                .run_events(&id)
                .unwrap()
                .iter()
                .filter(|event| event.kind == "run_pause_request_lost")
                .count(),
            1
        );
        driver.start_run("turn", manual_event()).unwrap();
    }

    #[test]
    fn operator_pause_stale_result_does_not_own_the_new_step() {
        let store = Arc::new(FailingSaveLeasedStore::healthy());
        let sop = test_sop("stale", SopExecutionMode::Auto, SopPriority::Normal);
        let mut old = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        let first = old.start_run("stale", manual_event()).unwrap();
        let id = extract_run_id(&first);
        let mut new = engine_with_sops(vec![sop]).with_store(store.clone());
        new.restore_runs();
        new.advance_step(id, completed(1, "new")).unwrap();
        let stale = old.advance_step(id, completed(1, "old")).unwrap_err();
        assert!(err_is_stale_run_copy(&stale));
        old.request_pause(id, None).unwrap();
        store.expire_claim_now(id);
        old.run_maintenance_tick();
        let run = store.load_run(id).unwrap().unwrap().run;
        assert_eq!(run.status, SopRunStatus::Failed);
        assert_eq!(run.step_results.len(), 1);
        assert_eq!(run.step_results[0].output, "new");
    }

    #[tokio::test]
    async fn operator_pause_old_turn_cannot_retire_a_successor() {
        use crate::ports::sop::{new_live_action_queue, scope_live_action_queue};
        for headless in [false, true] {
            let store = Arc::new(FailingSaveLeasedStore::healthy());
            let sop = test_sop("handoff", SopExecutionMode::Auto, SopPriority::Normal);
            let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
            let old = new_live_action_queue();
            let first = scope_live_action_queue(old.clone(), async {
                engine.start_run("handoff", manual_event()).unwrap()
            })
            .await;
            let id = extract_run_id(&first);
            let next = new_live_action_queue();
            if headless {
                assert!(engine.try_lease_headless_driver(id));
            } else {
                scope_live_action_queue(next.clone(), async {
                    engine.advance_step(id, completed(1, "ok")).unwrap()
                })
                .await;
            }
            drop(old);
            engine.request_pause(id, None).unwrap();
            store.expire_claim_now(id);
            engine.run_maintenance_tick();
            assert_eq!(store.claim_counts("handoff").unwrap(), (1, 1));
            assert!(store.expired_claims(&now_iso8601()).unwrap().is_empty());
            drop(next);
        }
    }

    #[test]
    fn operator_pause_inline_step_keeps_its_slot_across_lease_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("inline.db");
        let open = || {
            let sop = test_sop("inline", SopExecutionMode::Auto, SopPriority::Normal);
            engine_with_sops(vec![sop])
                .with_store(Arc::new(crate::sop::SqliteRunStore::open(&db).unwrap()))
        };
        let mut driver = open();
        let first = driver.start_run("inline", manual_event()).unwrap();
        assert!(matches!(first, SopRunAction::ExecuteStep { .. }));
        let id = extract_run_id(&first);
        driver.request_pause(id, None).unwrap();
        let mut observer = open();
        observer.restore_runs();
        let conn = rusqlite::Connection::open(&db).unwrap();

        let expire = || {
            assert_eq!(
                conn.execute(
                    "UPDATE sop_claims SET lease_expires='2000-01-01T00:00:00Z' WHERE run_id=?1",
                    [id],
                )
                .unwrap(),
                1
            );
        };

        // Hold the inline result across lease intervals without sleeping.
        for _ in 0..2 {
            expire();
            driver.run_maintenance_tick();
            observer.run_maintenance_tick();
            assert_eq!(
                driver.store.load_run(id).unwrap().unwrap().run.status,
                SopRunStatus::PauseRequested
            );
            assert_eq!(observer.store.claim_counts("inline").unwrap(), (1, 1));
            assert!(observer.start_run("inline", manual_event()).is_err());
        }
        driver.advance_step(id, completed(1, "once")).unwrap();
        let stored = driver.store.load_run(id).unwrap().unwrap();
        assert_eq!(stored.run.status, SopRunStatus::PausedByOperator);
        assert_eq!(stored.run.step_results.len(), 1);
        assert_eq!(stored.run.step_results[0].output, "once");
        assert_eq!(observer.store.claim_counts("inline").unwrap(), (0, 0));
        let competing = observer.start_run("inline", manual_event()).unwrap();
        observer.cancel_run(extract_run_id(&competing)).unwrap();

        // A different engine can own the next inline action after resume.
        observer.run_maintenance_tick();
        observer.resume_operator_pause(id, None).unwrap();
        observer.request_pause(id, None).unwrap();
        expire();
        observer.run_maintenance_tick();
        assert_eq!(observer.store.claim_counts("inline").unwrap(), (1, 1));
        assert!(matches!(
            observer.advance_step(id, completed(2, "last")).unwrap(),
            SopRunAction::Completed { .. }
        ));
        assert_eq!(observer.store.claim_counts("inline").unwrap(), (0, 0));
    }

    #[test]
    fn operator_pause_headless_handoff_does_not_leave_an_inline_driver() {
        let store = Arc::new(FailingSaveLeasedStore::healthy());
        let sop = test_sop("handoff", SopExecutionMode::Auto, SopPriority::Normal);
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let first = engine.start_run("handoff", manual_event()).unwrap();
        let id = extract_run_id(&first);
        assert!(engine.try_lease_headless_driver(id));
        engine.advance_step(id, completed(1, "done")).unwrap();
        assert!(!engine.try_lease_headless_driver(id));
        engine.release_headless_driver(id);

        // The task exited without driving step two. Its former inline caller
        // must not keep renewing the abandoned claim.
        engine.request_pause(id, None).unwrap();
        store.expire_claim_now(id);
        engine.run_maintenance_tick();
        assert_eq!(
            store.load_run(id).unwrap().unwrap().run.status,
            SopRunStatus::Failed
        );
        assert_eq!(store.claim_counts("handoff").unwrap(), (0, 0));
    }

    #[test]
    fn operator_pause_local_driver_keeps_its_heartbeat() {
        let store = Arc::new(FailingSaveLeasedStore::healthy());
        let sop = test_sop("live", SopExecutionMode::Auto, SopPriority::Normal);
        let mut driver = engine_with_sops(vec![sop]).with_store(store.clone());
        let first = driver.start_run("live", manual_event()).unwrap();
        let id = extract_run_id(&first);
        assert!(driver.try_lease_headless_driver(id));
        driver.request_pause(id, None).unwrap();
        store.expire_claim_now(id);
        driver.run_maintenance_tick();
        assert!(store.expired_claims(&now_iso8601()).unwrap().is_empty());
        assert_eq!(store.claim_counts("live").unwrap(), (1, 1));
        assert_eq!(
            store.load_run(id).unwrap().unwrap().run.status,
            SopRunStatus::PauseRequested
        );
    }

    #[test]
    fn operator_pause_cancel_wins_before_step_park() {
        assert_cancel_wins_park(false);
    }

    #[test]
    fn operator_pause_cancel_wins_retried_park_after_completed_step() {
        assert_cancel_wins_park(true);
    }

    fn assert_cancel_wins_park(completed_step: bool) {
        let store = Arc::new(FailingSaveLeasedStore::healthy());
        let lagging = Arc::new(LaggingLoadStore {
            inner: store.clone(),
            lagged: parking_lot::Mutex::new(None),
        });
        let sop = test_sop("race", SopExecutionMode::Auto, SopPriority::Normal);
        let mut driver = engine_with_sops(vec![sop.clone()]).with_store(lagging.clone());
        let first = driver.start_run("race", manual_event()).unwrap();
        let id = extract_run_id(&first);
        let mut other = engine_with_sops(vec![sop]).with_store(store.clone());
        other.restore_runs();
        if completed_step {
            // The pre-check sees Running. The next-step write must lose to pause.
            *lagging.lagged.lock() = store.load_run(id).unwrap();
        }
        other.request_pause(id, None).unwrap();
        let run_id = id.to_owned();
        *store.before_park.lock() = Some(Box::new(move || {
            assert_eq!(
                other.cancel_run_idempotent(&run_id, None, None).unwrap(),
                Some(CancelOutcome::Requested)
            );
        }));
        let stop = if completed_step {
            driver.advance_step(id, completed(1, "once"))
        } else {
            driver
                .before_driver_step(id)
                .map(|action| action.expect("must not execute"))
        };
        assert!(store.before_park.lock().is_none());
        assert!(
            matches!(stop, Ok(SopRunAction::Cancelled { .. })),
            "{stop:?}"
        );
        assert_eq!(store.claim_counts("race").unwrap(), (0, 0));
        driver.run_maintenance_tick();
        let run = store.load_run(id).unwrap().unwrap().run;
        assert_eq!(run.status, SopRunStatus::Cancelled);
        assert_eq!(run.step_results.len(), usize::from(completed_step));
        if completed_step {
            assert_eq!(run.step_results[0].step_number, 1);
            assert_eq!(run.step_results[0].output, "once");
        }
        let events = store.list_events(id).unwrap();
        assert_eq!(
            events.iter().filter(|e| e.kind == "run_cancelled").count(),
            1
        );
        assert!(!events.iter().any(|e| e.kind == "run_paused_by_operator"));
        assert!(driver.resume_operator_pause(id, None).is_err());
    }

    #[test]
    fn operator_pause_from_another_engine_is_seen_before_the_next_step() {
        let store = Arc::new(crate::sop::SqliteRunStore::open_in_memory().unwrap());
        let sop = test_sop("remote", SopExecutionMode::Auto, SopPriority::Normal);
        let mut driver = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        let first = driver.start_run("remote", manual_event()).unwrap();
        let id = extract_run_id(&first);
        let mut other = engine_with_sops(vec![sop]).with_store(store.clone());
        other.restore_runs();
        other.request_pause(id, None).unwrap();
        let action = driver.advance_step(id, completed(1, "once")).unwrap();
        assert!(matches!(action, SopRunAction::Pending { step: 2, .. }));
        assert_eq!(store.claim_counts("remote").unwrap(), (0, 0));
        driver.resume_operator_pause(id, None).unwrap();
        assert!(other.resume_operator_pause(id, None).is_err());
        assert_eq!(store.claim_counts("remote").unwrap(), (1, 1));
    }

    /// A cancel requested through another engine lands while the driver's
    /// step is in flight. At the step boundary the driver records the step's
    /// result and finishes the cancellation instead of stalling on its stale
    /// copy with the claim still held.
    #[test]
    fn cancel_requested_through_another_engine_finishes_at_the_driver_boundary() {
        let store: Arc<dyn SopRunStore> =
            Arc::new(super::super::store::SqliteRunStore::open_in_memory().unwrap());
        let sop = test_sop("remote-cancel", SopExecutionMode::Auto, SopPriority::Normal);
        let mut owner = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        let action = owner.start_run("remote-cancel", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let mut other = engine_with_sops(vec![sop]).with_store(store.clone());
        other.restore_runs();
        assert_eq!(
            other
                .cancel_run_idempotent(&run_id, None, Some("gateway:operator".into()))
                .unwrap(),
            Some(CancelOutcome::Requested)
        );

        let action = owner
            .advance_step(&run_id, completed_step_result(1, "one"))
            .unwrap();
        assert!(
            matches!(action, SopRunAction::Cancelled { .. }),
            "got {action:?}"
        );
        let stored = store.load_run(&run_id).unwrap().unwrap();
        assert_eq!(stored.run.status, SopRunStatus::Cancelled);
        assert_eq!(
            stored
                .run
                .step_results
                .iter()
                .map(|r| r.step_number)
                .collect::<Vec<_>>(),
            vec![1],
            "the step that ran is recorded"
        );
        assert_eq!(store.claim_counts("remote-cancel").unwrap(), (0, 0));
        assert!(!owner.active_runs().contains_key(&run_id));
    }

    /// The adopted cancellation request is on a later step than the result: the
    /// other engine advanced the run before cancelling it. The stale driver
    /// still finishes the cancellation at its boundary rather than leave the run
    /// claimed with nobody finishing it; the late result is not recorded.
    #[test]
    fn remote_cancel_on_a_later_step_is_finished_at_a_stale_driver_boundary() {
        let store: Arc<dyn SopRunStore> =
            Arc::new(super::super::store::SqliteRunStore::open_in_memory().unwrap());
        let sop = four_step_sop("cancel-later-step");
        let mut owner = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        let action = owner
            .start_run("cancel-later-step", manual_event())
            .unwrap();
        let run_id = extract_run_id(&action).to_string();

        let mut other = engine_with_sops(vec![sop]).with_store(store.clone());
        other.restore_runs();
        other
            .advance_step(&run_id, completed_step_result(1, "one"))
            .unwrap();
        assert_eq!(
            other
                .cancel_run_idempotent(&run_id, None, Some("gateway:operator".into()))
                .unwrap(),
            Some(CancelOutcome::Requested)
        );

        let action = owner
            .advance_step(&run_id, completed_step_result(1, "one, late"))
            .unwrap();
        assert!(
            matches!(action, SopRunAction::Cancelled { .. }),
            "got {action:?}"
        );
        let stored = store.load_run(&run_id).unwrap().unwrap();
        assert_eq!(stored.run.status, SopRunStatus::Cancelled);
        assert_eq!(
            stored
                .run
                .step_results
                .iter()
                .map(|r| (r.step_number, r.output.as_str()))
                .collect::<Vec<_>>(),
            vec![(1, "one")],
            "only the result the stored run recorded survives"
        );
        let dropped = store
            .list_events(&run_id)
            .unwrap()
            .into_iter()
            .find(|e| e.kind == "step_result_stale")
            .expect("the dropped late result is on the run's trail");
        assert_eq!(dropped.payload["step"], 1);
        assert_eq!(dropped.payload["current_step"], 2);
        assert_eq!(store.claim_counts("cancel-later-step").unwrap(), (0, 0));
    }

    /// A cancel through an engine whose copy is out of date is decided against
    /// the stored run: the run was approved and is running elsewhere, so the
    /// cancel is requested rather than applied to the gate the copy remembers.
    #[test]
    fn cancel_through_a_stale_engine_is_decided_against_the_stored_run() {
        let store: Arc<dyn SopRunStore> =
            Arc::new(super::super::store::SqliteRunStore::open_in_memory().unwrap());
        let mut sop = test_sop("stale-cancel", SopExecutionMode::Auto, SopPriority::Normal);
        sop.steps[1].requires_confirmation = true;
        let mut owner = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        let action = owner.start_run("stale-cancel", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        owner
            .advance_step(&run_id, completed_step_result(1, "one"))
            .unwrap();
        let mut stale = engine_with_sops(vec![sop]).with_store(store.clone());
        stale.restore_runs();
        approve_gate_cli(&mut owner, &run_id);

        let outcome = stale
            .cancel_run_idempotent(&run_id, None, Some("gateway:operator".into()))
            .unwrap();
        assert_eq!(outcome, Some(CancelOutcome::Requested));
        assert_eq!(
            store.load_run(&run_id).unwrap().unwrap().run.status,
            SopRunStatus::CancelRequested
        );
    }

    /// Another writer re-saved the parked run without changing its gate. A
    /// decision through an engine holding the older copy goes ahead against the
    /// adopted record, and adopting it is not recorded as a refusal.
    #[test]
    fn decision_on_a_stale_copy_of_the_same_gate_goes_ahead() {
        let store: Arc<dyn SopRunStore> =
            Arc::new(super::super::store::SqliteRunStore::open_in_memory().unwrap());
        let mut sop = test_sop("same-gate", SopExecutionMode::Auto, SopPriority::Normal);
        sop.steps[1].requires_confirmation = true;
        let mut owner = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        let action = owner.start_run("same-gate", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        owner
            .advance_step(&run_id, completed_step_result(1, "one"))
            .unwrap();
        let mut stale = engine_with_sops(vec![sop]).with_store(store.clone());
        stale.restore_runs();
        assert!(owner.persist_active_checked(&run_id));

        let action = approve_gate_cli(&mut stale, &run_id);
        assert!(
            matches!(action, SopRunAction::ExecuteStep { ref step, .. } if step.number == 2),
            "got {action:?}"
        );
        assert!(
            !store
                .list_events(&run_id)
                .unwrap()
                .iter()
                .any(|e| e.kind == "run_copy_stale")
        );
    }

    /// Another writer lands between the pre-check and the write, and the
    /// stale copy's next step parks at a gate. The park write is refused too,
    /// so the copy neither presents the gate nor keeps its stale parked state.
    #[test]
    fn stale_copy_is_refused_at_the_park_write() {
        let inner: Arc<dyn SopRunStore> =
            Arc::new(super::super::store::SqliteRunStore::open_in_memory().unwrap());
        let lagging = Arc::new(LaggingLoadStore {
            inner: inner.clone(),
            lagged: parking_lot::Mutex::new(None),
        });
        let mut sop = four_step_sop("late-park");
        sop.steps[1].requires_confirmation = true;
        let mut owner = engine_with_sops(vec![sop.clone()]).with_store(inner.clone());
        let action = owner.start_run("late-park", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        let mut stale = engine_with_sops(vec![sop]).with_store(lagging.clone());
        stale.restore_runs();
        let seen = inner.load_run(&run_id).unwrap().unwrap();
        let action = owner
            .advance_step(&run_id, completed_step_result(1, "one"))
            .unwrap();
        assert!(matches!(action, SopRunAction::WaitApproval { .. }));
        let before = inner.load_run(&run_id).unwrap().unwrap();
        *lagging.lagged.lock() = Some(seen);

        let err = stale
            .advance_step(&run_id, completed_step_result(1, "one again"))
            .unwrap_err();
        assert!(is_stale_copy_refusal(&err), "got {err}");
        let after = inner.load_run(&run_id).unwrap().unwrap();
        assert_eq!(
            after.revision, before.revision,
            "the park write must be refused"
        );
        assert_eq!(after.run.step_results[0].output, "one");
        assert_eq!(
            stale.active_runs()[&run_id].step_results[0].output,
            "one",
            "the stale engine adopts the stored record"
        );
    }

    mod stale_park_tests {
        use super::*;

        fn cancel_from_another_engine(sop: Sop, store: Arc<dyn SopRunStore>, run_id: &str) {
            let mut owner = engine_with_sops(vec![sop]).with_store(store);
            owner.restore_runs();
            owner.cancel_run(run_id).unwrap();
        }

        #[test]
        fn deterministic_park_refuses_a_cancelled_run() {
            let dir = tempfile::tempdir().unwrap();
            let mut sop = deterministic_sop("det-stale");
            sop.location = Some(dir.path().into());
            let store = Arc::new(InMemoryRunStore::new());
            let mut engine = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
            let first = engine.start_run(&sop.name, manual_event()).unwrap();
            let id = extract_run_id(&first);
            cancel_from_another_engine(sop, store, id);

            let error = engine
                .advance_deterministic_step(id, serde_json::json!("done"), None)
                .unwrap_err();
            assert!(err_is_stale_run_copy(&error), "{error}");
            assert_eq!(engine.get_run(id).unwrap().status, SopRunStatus::Cancelled);
        }

        #[test]
        fn failed_park_retry_adopts_the_stored_cancellation() {
            let mut sop = four_step_sop("retry-stale");
            sop.steps[1].requires_confirmation = true;
            let store = Arc::new(FailingSaveLeasedStore::healthy());
            let mut engine = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
            let first = engine.start_run(&sop.name, manual_event()).unwrap();
            let id = extract_run_id(&first);
            store.fail_next_save();
            engine
                .advance_step(id, completed_step_result(1, "done"))
                .unwrap();
            assert!(engine.is_park_persist_pending(id));
            cancel_from_another_engine(sop, store, id);

            engine.run_maintenance_tick();
            assert_eq!(engine.get_run(id).unwrap().status, SopRunStatus::Cancelled);
            assert!(!engine.is_park_persist_pending(id));
        }

        #[test]
        fn capacity_blocked_park_retry_adopts_the_stored_cancellation() {
            let mut sop = four_step_sop("capacity-stale");
            sop.steps[1].requires_confirmation = true;
            sop.max_pending_approvals = 1;
            sop.max_concurrent = 2;
            let store = Arc::new(InMemoryRunStore::new());
            let mut engine = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
            let first = engine.start_run(&sop.name, manual_event()).unwrap();
            let second = engine.start_run(&sop.name, manual_event()).unwrap();
            let first_id = extract_run_id(&first);
            let id = extract_run_id(&second);
            engine
                .advance_step(first_id, completed_step_result(1, "one"))
                .unwrap();
            let blocked = engine
                .advance_step(id, completed_step_result(1, "two"))
                .unwrap();
            assert!(
                matches!(blocked, SopRunAction::Pending { .. }),
                "{blocked:?}"
            );
            engine.cancel_run(first_id).unwrap();
            cancel_from_another_engine(sop, store, id);

            engine.run_maintenance_tick();
            assert_eq!(engine.get_run(id).unwrap().status, SopRunStatus::Cancelled);
        }

        // Both engines saw the first checkpoint. The owner has already parked
        // at the next checkpoint by the time the other engine tries its write.
        fn assert_rollback_keeps_new_checkpoint(
            decide: impl FnOnce(&mut SopEngine, DeterministicRunState) -> Result<SopRunAction>,
        ) {
            let dir = tempfile::tempdir().unwrap();
            let mut sop = deterministic_sop("competing-checkpoints");
            sop.location = Some(dir.path().into());
            sop.steps[1].on_failure = StepFailure::Goto { step: 3 };
            sop.steps[2].kind = SopStepKind::Checkpoint;
            let store = Arc::new(InMemoryRunStore::new());
            let lagging = Arc::new(LaggingLoadStore {
                inner: store.clone(),
                lagged: parking_lot::Mutex::new(None),
            });
            let mut owner = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
            let first = owner.start_run(&sop.name, manual_event()).unwrap();
            let id = extract_run_id(&first);
            let parked = owner
                .advance_deterministic_step(id, serde_json::json!("done"), None)
                .unwrap();
            let SopRunAction::CheckpointWait { state_file, .. } = parked else {
                panic!("expected the first checkpoint, got {parked:?}");
            };
            let state = SopEngine::load_deterministic_state(&state_file).unwrap();
            // Keep the two waits distinguishable without sleeping for a clock tick.
            owner.active_runs.get_mut(id).unwrap().waiting_since =
                Some("2020-01-01T00:00:00Z".into());
            assert!(owner.persist_active_checked(id));
            let old = store.load_run(id).unwrap().unwrap();
            let mut stale = engine_with_sops(vec![sop]).with_store(lagging.clone());
            stale.restore_runs();
            let advanced = owner.approve_step(id).unwrap();
            assert!(
                matches!(advanced, SopRunAction::CheckpointWait { .. }),
                "{advanced:?}"
            );
            let new = store.load_run(id).unwrap().unwrap();
            assert_eq!(new.run.current_step, 3);
            assert_ne!(old.run.waiting_since, new.run.waiting_since);
            // Model the owner advancing after the gate precheck: that read sees
            // the earlier record, but the store evaluates the write against the new one.
            *lagging.lagged.lock() = Some(old);

            let error = decide(&mut stale, state).unwrap_err();
            assert!(err_is_stale_run_copy(&error), "{error}");
            let adopted = stale.get_run(id).unwrap();
            assert_eq!(adopted.current_step, new.run.current_step);
            assert_eq!(adopted.waiting_since, new.run.waiting_since);
            assert_eq!(store.load_run(id).unwrap().unwrap().revision, new.revision);
        }

        #[test]
        fn checkpoint_denial_keeps_the_adopted_record() {
            assert_rollback_keeps_new_checkpoint(|engine, old| {
                engine.decide_checkpoint(&old.run_id, ApprovalDecision::Deny { reason: None })
            });
        }

        #[test]
        fn checkpoint_approval_keeps_the_adopted_wait_time() {
            assert_rollback_keeps_new_checkpoint(|engine, old| engine.approve_step(&old.run_id));
        }

        #[test]
        fn deterministic_resume_keeps_the_adopted_checkpoint() {
            assert_rollback_keeps_new_checkpoint(|engine, old| {
                engine.resume_deterministic_run(old)
            });
        }
    }

    /// The owner could not finish a cancellation (its terminal write failed),
    /// and another engine finished it instead. Maintenance adopts the stored
    /// terminal record instead of retrying the refused write every tick.
    #[test]
    fn maintenance_adopts_a_cancellation_another_engine_finished() {
        let store: Arc<dyn SopRunStore> =
            Arc::new(super::super::store::SqliteRunStore::open_in_memory().unwrap());
        let sop = test_sop(
            "finished-elsewhere",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        );
        let mut owner = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        let action = owner
            .start_run("finished-elsewhere", manual_event())
            .unwrap();
        let run_id = extract_run_id(&action).to_string();
        assert_eq!(
            owner
                .cancel_run_idempotent(&run_id, None, Some("gateway:operator".into()))
                .unwrap(),
            Some(CancelOutcome::Requested)
        );
        // At its boundary the driver recorded the step's result, then the
        // cancellation's terminal write failed.
        owner
            .active_runs
            .get_mut(&run_id)
            .unwrap()
            .step_results
            .push(completed_step_result(1, "one"));
        owner.cancellation_finalization_ready.insert(run_id.clone());

        let mut other = engine_with_sops(vec![sop]).with_store(store.clone());
        other.restore_runs();
        assert_eq!(
            store.load_run(&run_id).unwrap().unwrap().run.status,
            SopRunStatus::Cancelled
        );

        owner.run_maintenance_tick();
        assert!(
            !owner.cancellation_finalization_ready.contains(&run_id),
            "the retry ends once the stored record is adopted"
        );
        assert!(!owner.active_runs().contains_key(&run_id));
        assert_eq!(
            owner.get_run(&run_id).map(|r| r.status),
            Some(SopRunStatus::Cancelled)
        );
    }

    /// A headless driver ran out of budget and exited, but its `Failed` write
    /// did not land; meanwhile another engine requested a cancel. Maintenance
    /// adopts the request and finishes the cancel instead of writing a stale
    /// `Failed` over it.
    #[test]
    fn maintenance_finishes_a_remote_cancel_instead_of_a_stale_budget_failure() {
        use super::super::store::{SqliteRunStore, testing::FailFirstTerminalWrite};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runs.db");
        let store: Arc<dyn SopRunStore> = Arc::new(SqliteRunStore::open(&path).unwrap());
        let owner_store = Arc::new(FailFirstTerminalWrite::new(
            SqliteRunStore::open(&path).unwrap(),
        ));
        let sop = test_sop(
            "budget-then-cancel",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        );
        let mut owner = engine_with_sops(vec![sop.clone()]).with_store(owner_store.clone());
        let action = owner
            .start_run("budget-then-cancel", manual_event())
            .unwrap();
        let run_id = extract_run_id(&action).to_string();
        // The driver already ran this step; its terminal write has not landed.
        owner
            .record_step_result(&run_id, completed_step_result(1, "one"))
            .unwrap();
        assert!(owner.fail_headless_step_budget(&run_id).is_err());
        assert!(owner_store.fired());

        let mut other = engine_with_sops(vec![sop]).with_store(store.clone());
        other.restore_runs();
        assert_eq!(
            other
                .cancel_run_idempotent(&run_id, None, Some("gateway:operator".into()))
                .unwrap(),
            Some(CancelOutcome::Requested)
        );

        owner.run_maintenance_tick();
        owner.run_maintenance_tick();
        let reopened = SqliteRunStore::open(&path).unwrap();
        let terminal = reopened.load_run(&run_id).unwrap().unwrap();
        assert_eq!(terminal.run.status, SopRunStatus::Cancelled);
        assert_eq!(terminal.run.step_results.len(), 1);
        assert_eq!(terminal.run.step_results[0].output, "one");
        let detail = super::super::types::SopRunDetail::from_run(&terminal.run, false);
        assert_eq!(detail.steps.len(), 1);
        assert_eq!(
            (detail.steps[0].step_number, detail.steps[0].output.as_str()),
            (1, "one")
        );
        assert_eq!(store.claim_counts("budget-then-cancel").unwrap(), (0, 0));
        assert!(!owner.active_runs().contains_key(&run_id));
    }

    struct CountingCapability {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl super::super::capability::SopCapability for CountingCapability {
        fn id(&self) -> &'static str {
            "count.calls"
        }

        fn describe(&self) -> super::super::capability::CapabilityInfo {
            super::super::capability::CapabilityInfo {
                id: self.id(),
                description: "Count executions",
                deterministic: true,
                idempotent: false,
                reversible: false,
                supports_retry: false,
                required_permissions: Vec::new(),
                input_schema: None,
                output_schema: None,
            }
        }

        fn execute(
            &self,
            _ctx: super::super::capability::CapabilityContext,
            _input: serde_json::Value,
        ) -> anyhow::Result<super::super::capability::CapabilityResult> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(super::super::capability::CapabilityResult::success(
                serde_json::json!({"ok": true}),
            ))
        }
    }

    /// The headless deterministic driver releases the engine lock between
    /// capabilities. A cancel requested through another engine in that gap
    /// must stop the next capability from running at all.
    #[test]
    fn stale_deterministic_copy_runs_no_capability_after_a_remote_cancel() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut registry = SopCapabilityRegistry::with_builtins();
        registry.register(CountingCapability {
            calls: calls.clone(),
        });
        let registry = Arc::new(registry);
        let mut sop = deterministic_sop_all_execute("det-remote-cancel");
        for step in &mut sop.steps {
            step.kind = SopStepKind::Capability;
            step.capability = Some("count.calls".into());
        }
        let store: Arc<dyn SopRunStore> =
            Arc::new(super::super::store::SqliteRunStore::open_in_memory().unwrap());
        let mut owner = engine_with_sops(vec![sop.clone()])
            .with_store(store.clone())
            .with_capabilities(registry.clone());
        let first = owner
            .start_run("det-remote-cancel", manual_event())
            .unwrap();
        let run_id = extract_run_id(&first).to_string();
        let second = owner
            .advance_headless_deterministic_step(&run_id, first)
            .unwrap();
        assert!(
            matches!(second, SopRunAction::DeterministicStep { ref step, .. } if step.number == 2),
            "got {second:?}"
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        let mut other = engine_with_sops(vec![sop])
            .with_store(store.clone())
            .with_capabilities(registry);
        other.restore_runs();
        assert_eq!(
            other
                .cancel_run_idempotent(&run_id, None, Some("gateway:operator".into()))
                .unwrap(),
            Some(CancelOutcome::Requested)
        );

        let action = owner.advance_headless_deterministic_step(&run_id, second);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the second capability must not run"
        );
        assert!(
            matches!(action, Ok(SopRunAction::Cancelled { .. })),
            "got {action:?}"
        );
        let stored = store.load_run(&run_id).unwrap().unwrap();
        assert_eq!(stored.run.status, SopRunStatus::Cancelled);
        assert_eq!(store.claim_counts("det-remote-cancel").unwrap(), (0, 0));
    }

    /// Requests the run's cancellation through another engine while it runs,
    /// the way an operator cancel lands during a long capability. The first
    /// call returns normally; every later call cancels before returning.
    struct CancelThroughAnotherEngine {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        other: Arc<parking_lot::Mutex<Option<SopEngine>>>,
    }

    impl super::super::capability::SopCapability for CancelThroughAnotherEngine {
        fn id(&self) -> &'static str {
            "cancel.elsewhere"
        }

        fn describe(&self) -> super::super::capability::CapabilityInfo {
            super::super::capability::CapabilityInfo {
                id: self.id(),
                description: "Cancel the run through another engine",
                deterministic: true,
                idempotent: false,
                reversible: false,
                supports_retry: false,
                required_permissions: Vec::new(),
                input_schema: None,
                output_schema: None,
            }
        }

        fn execute(
            &self,
            ctx: super::super::capability::CapabilityContext,
            _input: serde_json::Value,
        ) -> anyhow::Result<super::super::capability::CapabilityResult> {
            if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0
                && let Some(other) = self.other.lock().as_mut()
            {
                other.restore_runs();
                assert_eq!(
                    other
                        .cancel_run_idempotent(&ctx.run_id, None, Some("gateway:operator".into()))
                        .unwrap(),
                    Some(CancelOutcome::Requested)
                );
            }
            Ok(super::super::capability::CapabilityResult::success(
                serde_json::json!({"ok": true}),
            ))
        }
    }

    /// A cancel requested through another engine while the driver's second
    /// capability runs. Whether the write after it hands out a third step or
    /// finishes the run, it is refused, and the driver finishes the adopted
    /// cancellation instead of exiting with the run still claimed.
    fn assert_cancel_during_a_capability_is_finished(steps: u32) {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let other = Arc::new(parking_lot::Mutex::new(None));
        let mut registry = SopCapabilityRegistry::with_builtins();
        registry.register(CancelThroughAnotherEngine {
            calls: calls.clone(),
            other: other.clone(),
        });
        let registry = Arc::new(registry);
        let mut sop = deterministic_sop_all_execute("det-cancel-mid-step");
        while sop.steps.len() < steps as usize {
            let number = sop.steps.len() as u32 + 1;
            sop.steps.push(SopStep {
                number,
                title: format!("Step {number}"),
                body: format!("Do step {number}"),
                kind: SopStepKind::Execute,
                ..SopStep::default()
            });
        }
        for step in &mut sop.steps {
            step.kind = SopStepKind::Capability;
            step.capability = Some("cancel.elsewhere".into());
        }
        let store: Arc<dyn SopRunStore> =
            Arc::new(super::super::store::SqliteRunStore::open_in_memory().unwrap());
        let mut owner = engine_with_sops(vec![sop.clone()])
            .with_store(store.clone())
            .with_capabilities(registry.clone());
        *other.lock() = Some(
            engine_with_sops(vec![sop])
                .with_store(store.clone())
                .with_capabilities(registry),
        );
        let first = owner
            .start_run("det-cancel-mid-step", manual_event())
            .unwrap();
        let run_id = extract_run_id(&first).to_string();
        let second = owner
            .advance_headless_deterministic_step(&run_id, first)
            .unwrap();
        assert!(
            matches!(second, SopRunAction::DeterministicStep { ref step, .. } if step.number == 2),
            "got {second:?}"
        );

        let action = owner.advance_headless_deterministic_step(&run_id, second);
        assert!(
            matches!(action, Ok(SopRunAction::Cancelled { .. })),
            "got {action:?}"
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        let stored = store.load_run(&run_id).unwrap().unwrap();
        assert_eq!(stored.run.status, SopRunStatus::Cancelled);
        assert_eq!(store.claim_counts("det-cancel-mid-step").unwrap(), (0, 0));
        assert!(!owner.active_runs().contains_key(&run_id));
    }

    #[test]
    fn cancel_during_the_final_capability_is_finished_by_the_driver() {
        assert_cancel_during_a_capability_is_finished(2);
    }

    #[test]
    fn cancel_during_a_capability_is_finished_at_the_next_dispatch_write() {
        assert_cancel_during_a_capability_is_finished(3);
    }

    /// The late rejection was first seen on runs resumed through an approval
    /// gate. On that path too, a step's output-schema rejection is recorded
    /// and retried before any later step is promoted.
    #[test]
    fn gate_resumed_step_records_schema_rejection_before_any_promotion() {
        let mut sop = four_step_sop("gated-reject");
        sop.steps[1].requires_confirmation = true;
        sop.steps[1].schema = Some(StepSchema {
            input: None,
            output: Some(required_object_schema("ok")),
        });
        sop.steps[1].on_failure = StepFailure::Retry { max: 1 };
        let mut engine = engine_with_sops(vec![sop]);
        let action = engine.start_run("gated-reject", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        let action = engine
            .advance_step(&run_id, completed_step_result(1, "one"))
            .unwrap();
        assert!(matches!(action, SopRunAction::WaitApproval { .. }));
        let action = approve_gate_cli(&mut engine, &run_id);
        assert!(matches!(action, SopRunAction::ExecuteStep { ref step, .. } if step.number == 2));

        let action = engine
            .advance_step(&run_id, completed_step_result(2, "prose, not an object"))
            .unwrap();
        assert!(
            !matches!(action, SopRunAction::ExecuteStep { ref step, .. } if step.number > 2),
            "a rejected step must not hand out a later step, got {action:?}"
        );
        let events = engine.run_events(&run_id).unwrap();
        let reject = events
            .iter()
            .position(|e| e.kind == "step_schema_reject" && e.payload["step"] == 2)
            .expect("the rejection is recorded");
        assert!(events[reject + 1..].iter().any(|e| e.kind == "step_retry"));
        assert!(
            !events
                .iter()
                .any(|e| e.kind == "step_promoted" && e.payload["from_step"] == 2),
            "no step may be promoted past the rejected step"
        );
        let run = &engine.active_runs()[&run_id];
        assert_eq!(run.current_step, 2);
        assert_eq!(
            run.step_results.last().map(|r| r.status),
            Some(SopStepStatus::Failed)
        );
    }

    #[test]
    fn headless_driver_lease_is_exclusive_until_released() {
        let mut engine = engine_with_sops(vec![]);
        assert!(engine.try_lease_headless_driver("run-a"));
        assert!(
            !engine.try_lease_headless_driver("run-a"),
            "a second driver for the same run must be refused"
        );
        assert!(
            engine.try_lease_headless_driver("run-b"),
            "leases are per run"
        );
        engine.release_headless_driver("run-a");
        assert!(engine.try_lease_headless_driver("run-a"));
        engine.release_headless_driver("never-leased");
    }

    #[test]
    fn cancel_run() {
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        engine.cancel_run(&run_id).unwrap();
        assert!(engine.active_runs().is_empty());
        let finished = engine.finished_runs(None);
        assert_eq!(finished[0].status, SopRunStatus::Cancelled);
    }

    #[test]
    fn cancel_unknown_run_fails() {
        let mut engine = engine_with_sops(vec![]);
        assert!(engine.cancel_run("nonexistent").is_err());
    }

    #[test]
    fn cancel_run_idempotent_unknown_run_returns_none() {
        let mut engine = engine_with_sops(vec![]);
        assert_eq!(
            engine
                .cancel_run_idempotent("nonexistent", None, None)
                .unwrap(),
            None
        );
    }

    #[test]
    fn running_cancel_is_idempotent_and_keeps_claim_until_boundary() {
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )])
        .with_store(store.clone());
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        assert_eq!(
            engine
                .cancel_run_idempotent(&run_id, None, Some("gateway:operator".into()))
                .unwrap(),
            Some(CancelOutcome::Requested)
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::CancelRequested
        );
        assert!(engine.active_runs().contains_key(&run_id));
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (1, 1),
            "the in-flight run must keep occupying the sole admission slot"
        );
        assert_eq!(
            engine
                .cancel_run_idempotent(&run_id, None, Some("gateway:operator".into()))
                .unwrap(),
            Some(CancelOutcome::AlreadyRequested)
        );

        engine
            .finish_requested_cancellation(&run_id)
            .unwrap()
            .expect("the driver boundary must finalize cancellation");
        assert_eq!(
            engine.cancel_run_idempotent(&run_id, None, None).unwrap(),
            Some(CancelOutcome::AlreadyTerminal(SopRunStatus::Cancelled))
        );
        assert_eq!(
            engine.finished_runs(None)[0].status,
            SopRunStatus::Cancelled
        );
    }

    #[test]
    fn cancel_run_idempotent_race_with_normal_completion_is_not_a_hard_error() {
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        // The run finishes normally before the cancel request lands.
        engine
            .finish_run(&run_id, SopRunStatus::Completed, None)
            .unwrap();

        assert_eq!(
            engine.cancel_run_idempotent(&run_id, None, None).unwrap(),
            Some(CancelOutcome::AlreadyTerminal(SopRunStatus::Completed)),
            "a cancel that loses the race to normal completion must be treated as terminal, not an error"
        );
        assert_eq!(
            engine.finished_runs(None)[0].status,
            SopRunStatus::Completed,
            "the run's actual completion status must survive the losing cancel attempt"
        );
    }

    #[test]
    fn cancel_run_records_durable_transition_event() {
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        engine
            .cancel_run_idempotent(
                &run_id,
                Some("operator requested stop".to_string()),
                Some("gateway:operator".to_string()),
            )
            .unwrap();

        let events = engine.run_events(&run_id).unwrap();
        let requested = events
            .iter()
            .find(|e| e.kind == "run_cancel_requested")
            .expect("cancel must append a durable run_cancel_requested event");
        assert_eq!(requested.reason.as_deref(), Some("operator requested stop"));
        assert_eq!(requested.actor.as_deref(), Some("gateway:operator"));

        engine
            .finish_requested_cancellation(&run_id)
            .unwrap()
            .expect("the next boundary must finish cancellation");
        let events = engine.run_events(&run_id).unwrap();
        let cancelled = events
            .iter()
            .find(|e| e.kind == "run_cancelled")
            .expect("cancel must append a durable run_cancelled event");
        assert_eq!(cancelled.reason.as_deref(), Some("operator requested stop"));
        assert_eq!(cancelled.actor.as_deref(), Some("gateway:operator"));

        // The idempotent no-op on an already-terminal run must not append a
        // second event.
        engine.cancel_run_idempotent(&run_id, None, None).unwrap();
        let events_after = engine.run_events(&run_id).unwrap();
        assert_eq!(
            events_after
                .iter()
                .filter(|e| e.kind == "run_cancelled")
                .count(),
            1,
            "an idempotent repeat cancel must not append a second run_cancelled event"
        );
    }

    #[test]
    fn requested_cancel_terminal_persist_failure_retains_run_and_claim() {
        let store = std::sync::Arc::new(FailingAppendStore {
            inner: InMemoryRunStore::new(),
            fail: std::sync::atomic::AtomicBool::new(false),
            fail_save: std::sync::atomic::AtomicBool::new(false),
            fail_finish: std::sync::atomic::AtomicBool::new(false),
        });
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )])
        .with_store(store.clone());
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        assert_eq!(
            engine
                .cancel_run_idempotent(&run_id, None, Some("gateway:operator".into()))
                .unwrap(),
            Some(CancelOutcome::Requested)
        );
        // Only the terminal write at the safe boundary is made to fail.
        store
            .fail_finish
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let err = engine
            .finish_requested_cancellation(&run_id)
            .expect_err("a failed terminal persist must reject boundary completion");

        assert!(
            err_is_terminal_persistence_retained(&err),
            "the failure must be the typed retryable marker, not an unclassified error: {err}"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::CancelRequested,
            "a failed terminal persist must leave the run requested and active"
        );
        assert!(
            engine.active_runs().contains_key(&run_id),
            "the run must stay in the engine's active set"
        );
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (1, 1),
            "a failed terminal persist must keep the admission claim"
        );

        store
            .fail_finish
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let summary = engine.run_maintenance_tick();
        assert_eq!(
            summary.finalized_cancellations, 1,
            "maintenance owns eventual finalization after the boundary retry budget is exhausted"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::Cancelled
        );
        assert!(!engine.active_runs().contains_key(&run_id));
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (0, 0),
            "eventual finalization must release the retained admission claim"
        );
    }

    #[test]
    fn step_budget_terminal_persist_failure_retries_in_maintenance() {
        let store = std::sync::Arc::new(FailingAppendStore {
            inner: InMemoryRunStore::new(),
            fail: std::sync::atomic::AtomicBool::new(false),
            fail_save: std::sync::atomic::AtomicBool::new(false),
            fail_finish: std::sync::atomic::AtomicBool::new(false),
        });
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Deterministic,
            SopPriority::Normal,
        )])
        .with_store(store.clone());
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        store
            .fail_finish
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let error = engine
            .fail_headless_step_budget(&run_id)
            .expect_err("the exhausted driver must retain a failed terminal write");
        assert!(err_is_terminal_persistence_retained(&error));
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::Running,
            "the durable active state remains authoritative until terminal persistence succeeds"
        );
        assert_eq!(store.claim_counts("s1").unwrap(), (1, 1));

        store
            .fail_finish
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let summary = engine.run_maintenance_tick();
        assert_eq!(summary.finalized_step_budget_failures, 1);
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::Failed
        );
        assert!(!engine.active_runs().contains_key(&run_id));
        assert_eq!(store.claim_counts("s1").unwrap(), (0, 0));
        assert!(engine.run_maintenance_tick().is_empty());
    }

    #[test]
    fn cancellation_boundary_retries_transient_terminal_failure() {
        let store = std::sync::Arc::new(FailFirstFinishStore::new());
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )])
        .with_store(store.clone());
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        engine
            .cancel_run_idempotent(&run_id, None, Some("gateway:operator".into()))
            .unwrap();

        let terminal = engine
            .finish_requested_cancellation(&run_id)
            .expect("the safe boundary should retry a transient terminal failure")
            .expect("the requested cancellation should become terminal");

        assert!(matches!(terminal, SopRunAction::Cancelled { .. }));
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::Cancelled
        );
        assert!(!engine.active_runs().contains_key(&run_id));
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (0, 0),
            "the successful boundary retry must release the retained claim"
        );
        assert_eq!(
            engine
                .run_events(&run_id)
                .unwrap()
                .iter()
                .filter(|event| event.kind == "run_cancelled")
                .count(),
            1,
            "the retry must produce exactly one durable cancellation event"
        );
    }

    #[test]
    fn cancellation_request_persist_failure_rolls_back_state_and_keeps_claim() {
        let store = std::sync::Arc::new(FailingAppendStore {
            inner: InMemoryRunStore::new(),
            fail: std::sync::atomic::AtomicBool::new(false),
            fail_save: std::sync::atomic::AtomicBool::new(false),
            fail_finish: std::sync::atomic::AtomicBool::new(false),
        });
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )])
        .with_store(store.clone());
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        store
            .fail_save
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let err = engine
            .cancel_run_idempotent(&run_id, None, Some("gateway:operator".into()))
            .expect_err("an undurable cancellation request must be rejected");
        assert!(err_is_cancellation_persistence_retained(&err));
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::Running,
            "the in-memory requested state must roll back with the failed write"
        );
        assert_eq!(store.claim_counts("s1").unwrap(), (1, 1));
        assert!(
            engine
                .run_events(&run_id)
                .unwrap()
                .iter()
                .all(|event| event.kind != "run_cancel_requested"),
            "the request event and state snapshot must commit atomically"
        );
    }

    #[test]
    fn restore_finalizes_durable_cancellation_request_before_work_can_resume() {
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let sop = test_sop("s1", SopExecutionMode::Auto, SopPriority::Normal);
        let mut original = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
        let action = original.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        original
            .cancel_run_idempotent(&run_id, None, Some("gateway:operator".into()))
            .unwrap();
        assert_eq!(store.claim_counts("s1").unwrap(), (1, 1));

        let mut restored = engine_with_sops(vec![sop]).with_store(store.clone());
        restored.restore_runs();

        assert_eq!(
            restored.get_run(&run_id).unwrap().status,
            SopRunStatus::Cancelled
        );
        assert!(!restored.active_runs().contains_key(&run_id));
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (0, 0),
            "startup is a safe boundary and must release the cancelled run's claim"
        );
    }

    #[test]
    fn cancel_run_idempotent_frees_a_gated_run_and_its_pending_pool_slot() {
        let mut sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        sop.max_concurrent = 5;
        sop.max_pending_approvals = 1;
        let mut engine = engine_with_sops(vec![sop]);

        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::WaitingApproval
        );
        assert!(
            matches!(engine.evaluate_admission("s1"), SopAdmission::Defer { .. }),
            "the pending-approval pool is full while the gated run waits"
        );

        assert_eq!(
            engine.cancel_run_idempotent(&run_id, None, None).unwrap(),
            Some(CancelOutcome::Cancelled)
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::Cancelled
        );
        assert!(!engine.active_runs().contains_key(&run_id));

        assert!(
            matches!(engine.evaluate_admission("s1"), SopAdmission::Admit),
            "cancelling the gated run must free its pending-pool slot"
        );
        let second = engine
            .start_run("s1", manual_event())
            .expect("the freed slot must admit a fresh trigger");
        assert!(matches!(second, SopRunAction::WaitApproval { .. }));

        // A late resolution attempt on the now-cancelled gate must be a safe
        // no-op: no error, no panic, and the cancelled run is left untouched.
        let outcome = engine
            .resolve_via_broker(
                &run_id,
                ApprovalDecision::Approve,
                ApprovalPrincipal::cli(None),
            )
            .expect("a late resolve on a cancelled run must not error");
        assert!(
            matches!(
                outcome,
                super::super::approval::BrokerOutcome::Resolved(ResolveOutcome::AlreadyResolved)
            ),
            "a cancelled run reads as already-resolved (idempotent, no ledger row): {outcome:?}"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::Cancelled,
            "the late resolve must not mutate the cancelled run"
        );
    }

    #[test]
    fn cancel_run_idempotent_cancels_a_paused_checkpoint_run_and_late_resolve_is_a_safe_noop() {
        let sop = deterministic_sop("det-cancel-checkpoint");
        let mut engine = engine_with_sops(vec![sop]);

        let action = engine
            .start_run("det-cancel-checkpoint", manual_event())
            .unwrap();
        let run_id = extract_run_id(&action).to_string();
        let checkpoint = engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1-out"), None)
            .unwrap();
        assert!(matches!(checkpoint, SopRunAction::CheckpointWait { .. }));
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint
        );

        assert_eq!(
            engine.cancel_run_idempotent(&run_id, None, None).unwrap(),
            Some(CancelOutcome::Cancelled)
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::Cancelled
        );
        assert!(!engine.active_runs().contains_key(&run_id));

        let outcome = engine
            .resolve_via_broker(
                &run_id,
                ApprovalDecision::Approve,
                ApprovalPrincipal::cli(None),
            )
            .expect("a late resolve on a cancelled checkpoint must not error");
        assert!(
            matches!(
                outcome,
                super::super::approval::BrokerOutcome::Resolved(ResolveOutcome::AlreadyResolved)
            ),
            "a cancelled checkpoint reads as already-resolved (idempotent, no ledger row): {outcome:?}"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::Cancelled,
            "the late resolve must not mutate the cancelled run"
        );
    }

    #[test]
    fn finish_unknown_run_returns_error_without_mutating_engine() {
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )]);

        let error = engine
            .finish_run("nonexistent", SopRunStatus::Failed, Some("failed".into()))
            .expect_err("finishing an unknown run must return an error");

        assert!(
            error
                .to_string()
                .contains("Active run not found: nonexistent")
        );
        assert!(engine.active_runs().is_empty());
        assert!(engine.finished_runs(None).is_empty());

        let action = engine
            .start_run("s1", manual_event())
            .expect("the engine must remain usable after an unknown finish");
        assert!(matches!(action, SopRunAction::ExecuteStep { .. }));
    }

    // ── Failure cause retention ────────────

    /// A failed run must record WHY it failed. Regression coverage: the
    /// reason was accepted by `finish_run` and dropped, so a terminal `failed`
    /// row carried no cause and the event log had no terminal failure row —
    /// leaving unattended runs undiagnosable once the transcript was gone.
    #[test]
    fn failed_run_retains_its_failure_reason_and_records_a_terminal_event() {
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )])
        .with_store(store.clone());

        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        // Default `on_failure` is `Fail`, so a failed step result routes
        // straight to a terminal failure carrying the step's output as cause.
        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Failed,
                    output: "disk quota exceeded".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();
        assert!(matches!(action, SopRunAction::Failed { .. }));

        // 1. The in-memory terminal record explains itself.
        let finished = engine.get_run(&run_id).expect("a retained terminal run");
        assert_eq!(finished.status, SopRunStatus::Failed);
        let reason = finished
            .failure_reason
            .as_deref()
            .expect("a failed run must record its cause, not just its status");
        assert!(
            reason.contains("disk quota exceeded"),
            "the cause must name what actually went wrong, got: {reason}"
        );

        // 2. The durable terminal row carries it too — this is what an operator
        //    reads back from `runs.db` after a restart, with no transcript.
        let persisted = store
            .load_run(&run_id)
            .unwrap()
            .expect("a terminal row in the store");
        assert_eq!(persisted.run.status, SopRunStatus::Failed);
        assert_eq!(
            persisted.run.failure_reason.as_deref(),
            Some(reason),
            "the persisted terminal row must carry the same cause as the in-memory record"
        );

        // 3. The audit trail explains the terminal transition the way it already
        //    explains gates and promotions.
        let events = engine.run_events(&run_id).unwrap();
        let failure_event = events
            .iter()
            .find(|event| event.kind == "run_failed")
            .expect("a terminal failure must append a run_failed audit row");
        assert_eq!(failure_event.reason.as_deref(), Some(reason));
    }

    /// The cause is failure-only: completing or cancelling a run must not
    /// invent one, and must not append a `run_failed` audit row.
    #[test]
    fn non_failed_terminal_runs_record_no_failure_cause() {
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )])
        .with_store(store.clone());

        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        engine.cancel_run(&run_id).unwrap();

        let finished = engine.get_run(&run_id).expect("a retained terminal run");
        assert_eq!(finished.status, SopRunStatus::Cancelled);
        assert!(
            finished.failure_reason.is_none(),
            "a cancelled run has no failure to explain"
        );
        assert!(
            engine
                .run_events(&run_id)
                .unwrap()
                .iter()
                .all(|event| event.kind != "run_failed"),
            "only a Failed terminal transition may append a run_failed row"
        );
    }

    // ── Concurrency ─────────────────────────────────────

    #[test]
    fn per_sop_concurrency_limit() {
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )]);
        // max_concurrent = 1 by default
        engine.start_run("s1", manual_event()).unwrap();
        assert!(!engine.can_start("s1"));
        assert!(engine.start_run("s1", manual_event()).is_err());
    }

    #[test]
    fn global_concurrency_limit() {
        let sops = vec![
            test_sop("s1", SopExecutionMode::Auto, SopPriority::Normal),
            test_sop("s2", SopExecutionMode::Auto, SopPriority::Normal),
        ];
        let mut engine = SopEngine::new(SopConfig {
            max_concurrent_total: 1,
            ..SopConfig::default()
        });
        engine.sops = sops;

        engine.start_run("s1", manual_event()).unwrap();
        assert!(!engine.can_start("s2"));
    }

    #[test]
    fn start_run_uses_store_claims_across_engine_instances() {
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let sops = vec![test_sop("s1", SopExecutionMode::Auto, SopPriority::Normal)];
        let mut first = engine_with_sops(sops.clone()).with_store(store.clone());
        let mut second = engine_with_sops(sops).with_store(store.clone());

        let action = first.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        assert!(
            !second.can_start("s1"),
            "read-only admission check must see the shared store claim"
        );
        assert!(
            second.start_run("s1", manual_event()).is_err(),
            "CAS claim must block a second engine with an empty local active map"
        );

        first.cancel_run(&run_id).unwrap();
        assert!(
            second.can_start("s1"),
            "finishing the first run releases the shared claim slot"
        );
        assert!(second.start_run("s1", manual_event()).is_ok());
    }

    #[test]
    fn pending_pool_cap_is_shared_across_engines_via_store() {
        // `max_pending_approvals` must bound the pending pool across ALL engine
        // holders of the shared store, not just this process's local active map. A
        // run parked at approval by one engine (persisted, exec claim released) must
        // count against a second engine's admission decision - otherwise two engines
        // sharing a store admit past the cap.
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let mut sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        sop.max_concurrent = 5; // exec slots are not the limiter here...
        sop.max_pending_approvals = 1; // ...the pending-approval pool is.
        let sops = vec![sop];
        let mut first = engine_with_sops(sops.clone()).with_store(store.clone());
        let second = engine_with_sops(sops).with_store(store.clone());

        // First engine parks a run at approval (releases its exec claim, persists).
        let action = first.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        assert_eq!(
            first.get_run(&run_id).unwrap().status,
            SopRunStatus::WaitingApproval
        );

        // Second engine's LOCAL active map is empty, yet the shared store shows the
        // parked run, so the pending pool reads full -> the trigger is deferred, not
        // admitted past the cap.
        assert!(
            second.active_runs.is_empty(),
            "second engine has no local runs"
        );
        assert!(
            matches!(second.evaluate_admission("s1"), SopAdmission::Defer { .. }),
            "a sibling engine's persisted pending run must count against the cap"
        );
    }

    #[test]
    fn current_step_policy_name_matches_step_number_not_index() {
        // B#2: a routed SOP with NON-CONTIGUOUS step numbers. The policy lookup must
        // match the step whose `number` == current_step, not the step at that vec
        // index - otherwise a positional read silently unpolices (or mis-polices) the
        // gate.
        let mut engine = engine_with_sops(vec![]);
        let mut sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        sop.steps = vec![
            SopStep {
                number: 1,
                policy: None,
                ..SopStep::default()
            },
            SopStep {
                number: 5,
                policy: Some("prod".into()),
                ..SopStep::default()
            },
        ];
        engine.set_sops_for_test(vec![sop]);
        let now = now_iso8601();
        engine.active_runs.insert(
            "r1".to_string(),
            SopRun {
                run_id: "r1".to_string(),
                sop_name: "s1".to_string(),
                initiating_agent: None,
                memory_owner: None,
                trigger_event: manual_event(),
                frame_marker_id: "m".to_string(),
                status: SopRunStatus::WaitingApproval,
                current_step: 5,
                total_steps: 2,
                started_at: now.clone(),
                completed_at: None,
                failure_reason: None,
                step_results: Vec::new(),
                waiting_since: Some(now),
                llm_calls_saved: 0,
                revision: 0,
                revision_base: 0,
                decided_mode: None,
                decisions: std::collections::BTreeMap::new(),
            },
        );
        assert_eq!(
            engine.current_step_policy_name("r1").as_deref(),
            Some("prod"),
            "policy resolves by step number (5), not vec index"
        );
    }

    #[test]
    fn current_step_policy_name_treats_empty_or_whitespace_as_none() {
        // A TOML `policy = ""` step deserializes to `Some("")` (types.rs has no empty
        // normalization, unlike the Markdown parser's `policy:` bullet in mod.rs).
        // Without normalizing here, the broker would treat "" as a NAMED-but-absent
        // policy and fail closed (gate stuck waiting forever) - diverging from the
        // equivalent Markdown SOP, which normalizes empty to unpoliced (`None`).
        let mut engine = engine_with_sops(vec![]);
        let mut sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        sop.steps = vec![
            SopStep {
                number: 1,
                policy: Some(String::new()),
                ..SopStep::default()
            },
            SopStep {
                number: 2,
                policy: Some("   ".into()),
                ..SopStep::default()
            },
        ];
        engine.set_sops_for_test(vec![sop]);
        let now = now_iso8601();
        for (run_id, step) in [("r1", 1u32), ("r2", 2u32)] {
            engine.active_runs.insert(
                run_id.to_string(),
                SopRun {
                    run_id: run_id.to_string(),
                    sop_name: "s1".to_string(),
                    initiating_agent: None,
                    memory_owner: None,
                    trigger_event: manual_event(),
                    frame_marker_id: "m".to_string(),
                    status: SopRunStatus::WaitingApproval,
                    current_step: step,
                    total_steps: 2,
                    started_at: now.clone(),
                    completed_at: None,
                    failure_reason: None,
                    step_results: Vec::new(),
                    waiting_since: Some(now.clone()),
                    llm_calls_saved: 0,
                    revision: 0,
                    revision_base: 0,
                    decided_mode: None,
                    decisions: std::collections::BTreeMap::new(),
                },
            );
        }
        assert_eq!(
            engine.current_step_policy_name("r1"),
            None,
            "empty-string policy name normalizes to unpoliced, matching Markdown"
        );
        assert_eq!(
            engine.current_step_policy_name("r2"),
            None,
            "whitespace-only policy name also normalizes to unpoliced"
        );
    }

    #[test]
    fn capability_step_execution_increments_the_capability_executed_metric() {
        // record_capability_executed is called unconditionally in
        // execute_capability_step, before the result is inspected - so the counter
        // means "attempted", not "succeeded". Proves both the global and per-SOP
        // counters increment, and that a failing capability still counts as attempted.
        let metrics = std::sync::Arc::new(super::super::metrics::SopMetricsCollector::new());
        let mut engine = engine_with_sops(vec![]).with_metrics(metrics.clone());
        let sop = test_sop("s1", SopExecutionMode::Deterministic, SopPriority::Normal);
        engine.set_sops_for_test(vec![sop.clone()]);
        let now = now_iso8601();
        engine.active_runs.insert(
            "r1".to_string(),
            SopRun {
                run_id: "r1".to_string(),
                sop_name: "s1".to_string(),
                initiating_agent: None,
                memory_owner: None,
                trigger_event: manual_event(),
                frame_marker_id: "m".to_string(),
                status: SopRunStatus::Running,
                current_step: 1,
                total_steps: 1,
                started_at: now.clone(),
                completed_at: None,
                failure_reason: None,
                step_results: Vec::new(),
                waiting_since: None,
                llm_calls_saved: 0,
                revision: 0,
                revision_base: 0,
                decided_mode: None,
                decisions: std::collections::BTreeMap::new(),
            },
        );
        let step = SopStep {
            number: 1,
            kind: SopStepKind::Capability,
            capability: Some("noop".into()),
            ..SopStep::default()
        };
        engine
            .execute_capability_step(&sop, "r1", &step, serde_json::json!({}))
            .expect("noop capability always succeeds");
        assert_eq!(
            metrics.get_metric_value("sop.capability_executed"),
            Some(serde_json::json!(1)),
            "global counter increments on capability execution"
        );
        assert_eq!(
            metrics.get_metric_value("sop.s1.capability_executed"),
            Some(serde_json::json!(1)),
            "per-SOP counter increments too"
        );
    }

    #[test]
    fn gate_votes_are_per_step_and_canonical_per_subject() {
        // The broker tallies quorum from gate_votes_for_step(run_id, step). Votes are
        // scoped to the current step (a two-gate SOP does not reuse step-1 votes), and
        // the stored voter key is the CANONICAL subject: HTTP and WS share the paired
        // credential, so the same subject over both transports records ONE voter_key
        // (cannot inflate quorum), while a genuinely different source (CLI) is distinct.
        use crate::sop::approval::ApprovalPrincipal;
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let engine = engine_with_sops(vec![]).with_store(store);

        // Same subject "ZeroClawOperator" over HTTP then WS: collapses to gateway:ZeroClawOperator.
        engine
            .record_gate_vote(
                "run-1",
                1,
                "p",
                0,
                &ApprovalPrincipal::http(Some("ZeroClawOperator".into())),
            )
            .unwrap();
        engine
            .record_gate_vote(
                "run-1",
                1,
                "p",
                0,
                &ApprovalPrincipal::ws("c".into(), Some("ZeroClawOperator".into())),
            )
            .unwrap();
        // A repeat over HTTP: still the same canonical voter.
        engine
            .record_gate_vote(
                "run-1",
                1,
                "p",
                0,
                &ApprovalPrincipal::http(Some("ZeroClawOperator".into())),
            )
            .unwrap();
        // A CLI actor is a genuinely distinct source (cli:ZeroClawMaintainer).
        engine
            .record_gate_vote(
                "run-1",
                1,
                "p",
                0,
                &ApprovalPrincipal::cli(Some("ZeroClawMaintainer".into())),
            )
            .unwrap();
        // A vote on step 2 is a separate tally.
        engine
            .record_gate_vote(
                "run-1",
                2,
                "p",
                0,
                &ApprovalPrincipal::cli(Some("carol".into())),
            )
            .unwrap();

        // Engine surfaces the raw rows; the distinct voter_key count is the broker's
        // dedup, reproduced here to prove per-step scoping + subject canonicalization.
        let distinct = |step| {
            engine
                .gate_votes_for_step("run-1", step)
                .unwrap()
                .into_iter()
                .map(|v| v.voter_key)
                .collect::<std::collections::BTreeSet<_>>()
                .len()
        };
        assert_eq!(
            distinct(1),
            2,
            "gateway:ZeroClawOperator (http+ws collapsed) + cli:ZeroClawMaintainer = 2 distinct step-1 voters"
        );
        assert_eq!(
            distinct(2),
            1,
            "step-2 quorum does not include step-1 voters"
        );
        assert_eq!(distinct(3), 0, "no votes recorded for step 3");
    }

    #[test]
    fn record_gate_vote_is_idempotent_per_voter_and_policy() {
        // A repeat vote by the same voter under the same policy must not grow the
        // append-only ledger (the count already dedups by voter_key; this keeps a
        // retry from writing duplicate rows). A different policy is a distinct row.
        use crate::sop::approval::ApprovalPrincipal;
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let engine = engine_with_sops(vec![]).with_store(store);
        let zero_claw_operator = ApprovalPrincipal::cli(Some("ZeroClawOperator".into()));

        engine
            .record_gate_vote("run-1", 1, "prod", 0, &zero_claw_operator)
            .unwrap();
        engine
            .record_gate_vote("run-1", 1, "prod", 0, &zero_claw_operator)
            .unwrap();
        assert_eq!(
            engine.gate_votes_for_step("run-1", 1).unwrap().len(),
            1,
            "a repeat vote by the same voter under the same policy must not append a duplicate row"
        );

        engine
            .record_gate_vote("run-1", 1, "prod2", 0, &zero_claw_operator)
            .unwrap();
        assert_eq!(
            engine.gate_votes_for_step("run-1", 1).unwrap().len(),
            2,
            "a vote under a different policy is a distinct row"
        );
    }

    #[test]
    fn pending_pool_cap_is_enforced_when_active_runs_reach_later_approval() {
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let mut sop = test_sop("s1", SopExecutionMode::Auto, SopPriority::Normal);
        sop.max_concurrent = 2;
        sop.max_pending_approvals = 1;
        sop.steps[1].requires_confirmation = true;
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());

        let first = engine.start_run("s1", manual_event()).unwrap();
        let first_id = extract_run_id(&first).to_string();
        let second = engine.start_run("s1", manual_event()).unwrap();
        let second_id = extract_run_id(&second).to_string();
        assert_eq!(store.claim_counts("s1").unwrap(), (2, 2));

        let first_gate = engine
            .advance_step(
                &first_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Completed,
                    output: "first".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();
        assert!(matches!(first_gate, SopRunAction::WaitApproval { .. }));
        assert_eq!(
            engine.get_run(&first_id).unwrap().status,
            SopRunStatus::WaitingApproval
        );
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (1, 1),
            "the first parked run released its exec claim"
        );
        assert_eq!(engine.pending_count_for_sop("s1"), 1);

        let second_blocked = engine
            .advance_step(
                &second_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Completed,
                    output: "second".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();
        assert!(
            matches!(
                second_blocked,
                SopRunAction::Pending { step: 2, ref reason, .. }
                    if reason.contains("pending-approval pool full")
            ),
            "second run must not park past max_pending_approvals"
        );
        assert_eq!(
            engine.get_run(&second_id).unwrap().status,
            SopRunStatus::Pending
        );
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (1, 1),
            "the pending second run keeps its exec claim instead of parking claimless"
        );
        assert_eq!(
            engine.pending_count_for_sop("s1"),
            1,
            "only the first run counts against the pending approval pool"
        );
        let skipped = engine
            .advance_step(
                &second_id,
                SopStepResult {
                    step_number: 2,
                    status: SopStepStatus::Completed,
                    output: "unauthorized".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .expect_err("pending approval-cap backpressure must not be advanceable");
        assert!(
            skipped.to_string().contains("pending at gated step"),
            "unexpected advance error: {skipped}"
        );
        assert_eq!(
            engine.get_run(&second_id).unwrap().status,
            SopRunStatus::Pending,
            "the capped approval gate remains pending and cannot be bypassed"
        );
        let first_resumed = engine
            .resolve_gate(
                &first_id,
                ApprovalDecision::Approve,
                ApprovalPrincipal::cli(None),
            )
            .unwrap();
        assert!(matches!(first_resumed, ResolveOutcome::Resumed(_)));

        engine.run_maintenance_tick();
        assert_eq!(
            engine.get_run(&second_id).unwrap().status,
            SopRunStatus::WaitingApproval,
            "maintenance retries the blocked approval gate once pending capacity frees"
        );
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (1, 1),
            "the recovered second gate releases its kept claim while waiting"
        );

        let second_resumed = engine
            .resolve_gate(
                &second_id,
                ApprovalDecision::Approve,
                ApprovalPrincipal::cli(None),
            )
            .unwrap();
        assert!(matches!(second_resumed, ResolveOutcome::Resumed(_)));
    }

    #[test]
    fn pending_checkpoint_cap_cannot_be_advanced_without_gate() {
        let mut sop = deterministic_sop("det-cp-cap");
        sop.max_concurrent = 2;
        sop.max_pending_approvals = 1;
        let mut engine = engine_with_sops(vec![sop]);

        let first = engine
            .start_deterministic_run("det-cp-cap", manual_event())
            .unwrap();
        let first_id = extract_run_id(&first).to_string();
        let second = engine
            .start_deterministic_run("det-cp-cap", manual_event())
            .unwrap();
        let second_id = extract_run_id(&second).to_string();

        let first_checkpoint = engine
            .advance_deterministic_step(&first_id, serde_json::json!("first"), None)
            .unwrap();
        assert!(matches!(
            first_checkpoint,
            SopRunAction::CheckpointWait { .. }
        ));

        let second_blocked = engine
            .advance_deterministic_step(&second_id, serde_json::json!("second"), None)
            .unwrap();
        assert!(
            matches!(
                second_blocked,
                SopRunAction::Pending { step: 2, ref reason, .. }
                    if reason.contains("pending-approval pool full")
            ),
            "second checkpoint must not park past max_pending_approvals"
        );
        assert_eq!(
            engine.get_run(&second_id).unwrap().status,
            SopRunStatus::Pending
        );

        let skipped = engine
            .advance_step(
                &second_id,
                SopStepResult {
                    step_number: 2,
                    status: SopStepStatus::Completed,
                    output: "unauthorized checkpoint".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .expect_err("pending checkpoint-cap backpressure must not be advanceable");
        assert!(
            skipped.to_string().contains("pending at gated step"),
            "unexpected advance error: {skipped}"
        );
        assert_eq!(
            engine.get_run(&second_id).unwrap().status,
            SopRunStatus::Pending,
            "the capped checkpoint gate remains pending and cannot be bypassed"
        );
        let first_resumed = engine
            .decide_checkpoint(&first_id, ApprovalDecision::Approve)
            .unwrap();
        assert!(matches!(
            first_resumed,
            SopRunAction::DeterministicStep { .. }
        ));

        engine.run_maintenance_tick();
        assert_eq!(
            engine.get_run(&second_id).unwrap().status,
            SopRunStatus::PausedCheckpoint,
            "maintenance retries the blocked checkpoint once pending capacity frees"
        );
        assert_eq!(
            engine.exec_counts("det-cp-cap"),
            (1, 1),
            "the recovered second checkpoint releases its kept claim while paused"
        );

        let second_resumed = engine
            .decide_checkpoint(&second_id, ApprovalDecision::Approve)
            .unwrap();
        assert!(matches!(
            second_resumed,
            SopRunAction::DeterministicStep { .. }
        ));
    }

    #[test]
    fn pending_park_retry_respects_pending_pool_cap() {
        let store = std::sync::Arc::new(FailingSaveLeasedStore::healthy());
        let mut sop = test_sop("s1", SopExecutionMode::Auto, SopPriority::Normal);
        sop.max_concurrent = 2;
        sop.max_pending_approvals = 1;
        sop.steps[1].requires_confirmation = true;
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());

        let first = engine.start_run("s1", manual_event()).unwrap();
        let first_id = extract_run_id(&first).to_string();
        let second = engine.start_run("s1", manual_event()).unwrap();
        let second_id = extract_run_id(&second).to_string();
        assert_eq!(store.claim_counts("s1").unwrap(), (2, 2));

        store.fail_next_save();
        let first_gate = engine
            .advance_step(
                &first_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Completed,
                    output: "first".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();
        assert!(
            matches!(first_gate, SopRunAction::Pending { ref reason, .. }
                if reason.contains("park snapshot not yet durably persisted")),
            "failed first park persist must surface as durable pending, got {first_gate:?}"
        );
        assert_eq!(
            engine.get_run(&first_id).unwrap().status,
            SopRunStatus::WaitingApproval,
            "the in-memory gate remains parked while its claim is kept"
        );
        assert!(engine.is_park_persist_pending(&first_id));

        let second_gate = engine
            .advance_step(
                &second_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Completed,
                    output: "second".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();
        assert!(matches!(second_gate, SopRunAction::WaitApproval { .. }));
        assert_eq!(
            engine.pending_count_for_sop("s1"),
            1,
            "the second run fills the durable pending pool before retry"
        );
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (1, 1),
            "only the failed first park still holds an exec claim"
        );

        // Use a large timeout so the second run (parked at whole-second
        // `waiting_since`) cannot become overdue if the wall clock crosses a
        // second boundary between park and this tick. The first run is still a
        // timeout candidate because its waiting_since is back-dated below.
        engine.config.approval_timeout_secs = 3600;
        engine.active_runs.get_mut(&first_id).unwrap().waiting_since =
            Some("2000-01-01T00:00:00Z".to_string());
        let summary = engine.run_maintenance_tick();
        assert_eq!(
            summary.timed_out, 0,
            "timeout escalation must skip gates whose parked snapshot is still unpersisted"
        );
        assert!(
            summary.timeout_actions.is_empty(),
            "unpersisted parked gates must not produce timeout actions"
        );
        assert_eq!(
            summary.reaped_claims, 0,
            "the kept claim must not be reaped during the blocked retry"
        );
        assert!(
            engine.is_park_persist_pending(&first_id),
            "retry must keep tracking the first run while the pending pool is full"
        );
        assert_eq!(
            engine.pending_count_for_sop("s1"),
            1,
            "maintenance retry must not persist the first gate past the pending cap"
        );
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (1, 1),
            "the first run's claim remains held until its parked snapshot can persist"
        );
    }

    #[test]
    fn deterministic_start_uses_store_claims() {
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let sops = vec![deterministic_sop("det-sop")];
        let mut first = engine_with_sops(sops.clone()).with_store(store.clone());
        let mut second = engine_with_sops(sops).with_store(store);

        first.start_run("det-sop", manual_event()).unwrap();

        assert!(
            second.start_run("det-sop", manual_event()).is_err(),
            "deterministic runs must use the same CAS admission gate"
        );
    }

    #[test]
    fn direct_deterministic_start_cannot_bypass_admission() {
        // start_deterministic_run is public; a DIRECT call must enforce the admission
        // policy itself (not just can_start), so it cannot bypass Hold / Coalesce /
        // the pending-approval pool that start_run enforces.
        let sops = vec![deterministic_sop("det")];
        let mut engine = engine_with_sops(sops);
        engine
            .start_deterministic_run("det", manual_event())
            .unwrap(); // fills the single slot
        assert!(
            engine
                .start_deterministic_run("det", manual_event())
                .is_err(),
            "a direct deterministic start must be declined when admission denies it"
        );
    }

    #[test]
    fn coalesce_resolves_in_flight_run_across_engines() {
        // A2#3: the coalesced run id must come from the SHARED store, so an engine
        // with an empty local map still folds into a sibling engine's in-flight run
        // (Coalesce), not Defer (which would churn AMQP redeliveries).
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let mut sop = test_sop("s1", SopExecutionMode::Auto, SopPriority::Normal);
        sop.max_concurrent = 1;
        sop.admission_policy = crate::sop::types::SopAdmissionPolicy::Coalesce;
        let sops = vec![sop];
        let mut first = engine_with_sops(sops.clone()).with_store(store.clone());
        let second = engine_with_sops(sops).with_store(store);

        let action = first.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        assert!(
            second.active_runs.is_empty(),
            "second engine has no local runs"
        );
        match second.evaluate_admission("s1") {
            SopAdmission::Coalesce { existing_run_id } => assert_eq!(
                existing_run_id, run_id,
                "coalesces into the sibling engine's persisted in-flight run"
            ),
            other => panic!("expected Coalesce across engines, got {other:?}"),
        }
    }

    #[test]
    fn proposals_round_trip_through_engine_store_surface() {
        let engine = SopEngine::new(SopConfig::default());
        let now = now_iso8601();
        let proposal = ProposalRecord {
            id: "prop-1".to_string(),
            kind: ProposalKind::Update,
            status: ProposalStatus::Pending,
            source_run_id: Some("run-1".to_string()),
            sop_name: "s1".to_string(),
            target_content_hash: Some("sha256:abc".to_string()),
            manifest_toml: "[sop]\nname = \"s1\"\ndescription = \"S1\"\n".to_string(),
            procedure_markdown: "## Steps\n\n1. **Do** - It.\n".to_string(),
            provenance: serde_json::json!({"producer": "test"}),
            created_at: now.clone(),
            updated_at: now,
            status_reason: None,
            applied_at: None,
            applied_by: None,
            rollback_path: None,
        };

        engine.save_proposal(&proposal).unwrap();

        assert_eq!(
            engine.load_proposal("prop-1").unwrap().unwrap().sop_name,
            "s1"
        );
        assert_eq!(engine.list_proposals(None).unwrap().len(), 1);
        assert_eq!(
            engine
                .list_proposals(Some(ProposalStatus::Pending))
                .unwrap()
                .len(),
            1
        );
        assert!(
            engine
                .list_proposals(Some(ProposalStatus::Applied))
                .unwrap()
                .is_empty()
        );
    }

    // ── Cooldown ────────────────────────────────────────

    #[test]
    fn cooldown_blocks_immediate_restart() {
        let mut sop = test_sop("s1", SopExecutionMode::Auto, SopPriority::Normal);
        sop.cooldown_secs = 3600; // 1 hour
        let mut engine = engine_with_sops(vec![sop]);

        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        // Complete both steps
        engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Completed,
                    output: "ok".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();
        engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 2,
                    status: SopStepStatus::Completed,
                    output: "ok".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();

        // Cooldown not elapsed — should block
        assert!(!engine.can_start("s1"));
    }

    #[test]
    fn cooldown_is_shared_across_engine_instances() {
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let mut sop = test_sop("s1", SopExecutionMode::Auto, SopPriority::Normal);
        sop.cooldown_secs = 3600; // 1 hour
        let sops = vec![sop];
        let mut engine_a = engine_with_sops(sops.clone()).with_store(store.clone());
        let mut engine_b = engine_with_sops(sops.clone()).with_store(store.clone());
        let mut engine_c = engine_with_sops(sops).with_store(store.clone());

        // Engine A's run reaches the store as terminal with a completion well
        // past the cooldown window. A terminal record is written once, so it is
        // finished here directly with the old completion time.
        let action = engine_a.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        let stored = store.load_run(&run_id).unwrap().unwrap();
        let mut aged = stored.clone();
        aged.revision = stored.revision + 1;
        aged.run.status = SopRunStatus::Completed;
        aged.run.completed_at = Some("2000-01-01T00:00:00Z".to_string());
        store.finish_run(&run_id, &aged).unwrap();

        // The store reports an elapsed cooldown, so engine B may start.
        assert!(
            engine_b.can_start("s1"),
            "once the shared-store cooldown window passes, the second engine may start"
        );
        let action = engine_b.start_run("s1", manual_event()).unwrap();
        let run_b = extract_run_id(&action).to_string();
        engine_b
            .finish_run(&run_b, SopRunStatus::Completed, None)
            .unwrap();

        // Engine C never ran this SOP, so it has no local finished entry. It must
        // still see the cooldown B's run started via the shared store.
        assert!(
            !engine_c.can_start("s1"),
            "a third engine must observe the cooldown from the shared store"
        );
        assert!(
            engine_c.start_run("s1", manual_event()).is_err(),
            "start_run must bail while the shared-store cooldown is active"
        );
    }

    #[test]
    fn restore_runs_keeps_active_and_claims_aligned_over_cap() {
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let mut sop = test_sop("s1", SopExecutionMode::Auto, SopPriority::Normal);
        sop.max_concurrent = 1; // cap of 1, but seed 3 already-running runs
        let now = now_iso8601();
        for i in 0..3 {
            let run = SopRun {
                run_id: format!("restore-{i}"),
                sop_name: "s1".to_string(),
                initiating_agent: None,
                memory_owner: None,
                trigger_event: manual_event(),
                frame_marker_id: format!("marker-{i}"),
                status: SopRunStatus::Running,
                current_step: 1,
                total_steps: 2,
                started_at: now.clone(),
                completed_at: None,
                failure_reason: None,
                step_results: Vec::new(),
                waiting_since: None,
                llm_calls_saved: 0,
                revision: 0,
                revision_base: 0,
                decided_mode: None,
                decisions: std::collections::BTreeMap::new(),
            };
            store
                .save_run(&PersistedRun::new(
                    run,
                    now.clone(),
                    SopTriggerSource::Manual,
                ))
                .unwrap();
        }

        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        engine.restore_runs();

        // Every restored run is active...
        assert_eq!(engine.active_runs().len(), 3, "all over-cap runs restored");
        // ...and each has a live store claim (counts == active_runs.len()).
        let (per_sop, total) = store.claim_counts("s1").unwrap();
        assert_eq!(
            total,
            engine.active_runs().len(),
            "every active restored run must hold a live store claim"
        );
        assert_eq!(
            per_sop, 3,
            "all three claims are accounted for under the SOP"
        );
    }

    // ── Execution modes ─────────────────────────────────

    #[test]
    fn auto_mode_executes_immediately() {
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        assert!(matches!(action, SopRunAction::ExecuteStep { .. }));
    }

    #[test]
    fn supervised_mode_waits_on_first_step() {
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Supervised,
            SopPriority::Normal,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        assert!(matches!(action, SopRunAction::WaitApproval { .. }));
    }

    /// A recorded `deliver` call: `(notice, route, run_id, sop_name, step)`.
    type RecordedRouteCall = (
        crate::sop::approval::ApprovalNoticeKind,
        String,
        String,
        String,
        u32,
    );

    /// A route adapter that records every `deliver` call, so a test can assert the
    /// engine fired an out-of-band approval-request notice on park.
    #[derive(Default)]
    struct RecordingRouteAdapter {
        calls: std::sync::Arc<std::sync::Mutex<Vec<RecordedRouteCall>>>,
    }

    impl crate::sop::approval::ApprovalRouteAdapter for RecordingRouteAdapter {
        fn deliver(
            &self,
            kind: crate::sop::approval::ApprovalNoticeKind,
            route: &str,
            notice: &crate::sop::approval::GateNotice<'_>,
        ) -> anyhow::Result<()> {
            self.calls.lock().unwrap().push((
                kind,
                route.to_string(),
                notice.run_id.to_string(),
                notice.sop_name.to_string(),
                notice.step,
            ));
            Ok(())
        }
    }

    fn policied_supervised_engine(
        request_route: Option<&str>,
        adapter: std::sync::Arc<dyn crate::sop::approval::ApprovalRouteAdapter>,
    ) -> SopEngine {
        use zeroclaw_config::schema::ApprovalPolicyConfig;
        let mut config = SopConfig::default();
        config.approval.policies.insert(
            "prod".to_string(),
            ApprovalPolicyConfig {
                required_group: None,
                quorum: 0,
                request_route: request_route.map(String::from),
                escalation_route: None,
            },
        );
        // A supervised SOP whose first step names the `prod` policy, so starting it
        // parks at a policied approval gate.
        let mut sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        sop.steps[0].policy = Some("prod".to_string());
        engine_with_config_sops(config, vec![sop]).with_approval_broker(std::sync::Arc::new(
            crate::sop::approval::ApprovalBroker::with_route(adapter),
        ))
    }

    #[test]
    fn parking_at_a_policied_gate_delivers_the_request_route() {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let adapter = std::sync::Arc::new(RecordingRouteAdapter {
            calls: calls.clone(),
        });
        let mut engine = policied_supervised_engine(Some("discord.ops:123456789"), adapter);

        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        assert!(
            matches!(action, SopRunAction::WaitApproval { .. }),
            "supervised policied step parks for approval"
        );

        let recorded = calls.lock().unwrap().clone();
        assert_eq!(
            recorded.len(),
            1,
            "exactly one out-of-band request-route delivery fired on park"
        );
        let (notice, route, delivered_run, sop_name, step) = &recorded[0];
        assert_eq!(
            *notice,
            crate::sop::approval::ApprovalNoticeKind::Request,
            "parking sends the initial request notice"
        );
        assert_eq!(route, "discord.ops:123456789", "the policy's request_route");
        assert_eq!(delivered_run, &run_id, "carries the parked run id");
        assert_eq!(sop_name, "s1", "carries the SOP name");
        assert_eq!(*step, 1, "carries the parked step number");
    }

    #[test]
    fn park_withholds_the_request_route_until_the_snapshot_is_durable() {
        // A route notice must NOT fire for a gate whose parked snapshot is not yet
        // durable: when save_run fails at park, the exec claim is kept (fail-closed) and
        // the request-route delivery is withheld (retry_pending_park_persists re-issues
        // it once a retry persists the park).
        use zeroclaw_config::schema::ApprovalPolicyConfig;
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let adapter = std::sync::Arc::new(RecordingRouteAdapter {
            calls: calls.clone(),
        });
        let mut config = SopConfig::default();
        config.approval.policies.insert(
            "prod".to_string(),
            ApprovalPolicyConfig {
                required_group: None,
                quorum: 0,
                request_route: Some("discord.ops:1".to_string()),
                escalation_route: None,
            },
        );
        let mut sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        sop.steps[0].policy = Some("prod".to_string());
        let store = std::sync::Arc::new(FailingSaveStore {
            inner: InMemoryRunStore::new(),
        });
        let mut engine = engine_with_config_sops(config, vec![sop])
            .with_approval_broker(std::sync::Arc::new(
                crate::sop::approval::ApprovalBroker::with_route(adapter),
            ))
            .with_store(store);

        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        assert!(
            matches!(
                action,
                SopRunAction::Pending { ref reason, .. }
                    if reason.contains("park snapshot not yet durably persisted")
            ),
            "the supervised policied step reports durable-park backpressure"
        );
        assert!(
            calls.lock().unwrap().is_empty(),
            "no request-route delivery may fire while the parked snapshot is not durable"
        );
        assert!(
            engine.is_park_persist_pending(&run_id),
            "the run is tracked for a park-persist retry (claim kept, fail-closed)"
        );
    }

    #[test]
    fn parking_at_a_policied_gate_without_a_request_route_delivers_nothing() {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let adapter = std::sync::Arc::new(RecordingRouteAdapter {
            calls: calls.clone(),
        });
        // Same policied gate, but the policy names NO request_route.
        let mut engine = policied_supervised_engine(None, adapter);

        let action = engine.start_run("s1", manual_event()).unwrap();
        assert!(matches!(action, SopRunAction::WaitApproval { .. }));
        assert!(
            calls.lock().unwrap().is_empty(),
            "no request_route configured means no out-of-band delivery"
        );
    }

    #[test]
    fn step_by_step_waits_on_every_step() {
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::StepByStep,
            SopPriority::Normal,
        )]);

        // Step 1: WaitApproval
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        assert!(matches!(action, SopRunAction::WaitApproval { .. }));

        // Approve step 1
        let action = approve_gate_cli(&mut engine, &run_id);
        assert!(matches!(action, SopRunAction::ExecuteStep { .. }));

        // Complete step 1, step 2 should also WaitApproval
        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Completed,
                    output: "ok".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();
        assert!(matches!(action, SopRunAction::WaitApproval { .. }));
    }

    #[test]
    fn priority_based_critical_gates() {
        // [SEC-FLIP] Critical/High under PriorityBased now GATE (was auto-execute).
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::PriorityBased,
            SopPriority::Critical,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        assert!(
            matches!(action, SopRunAction::WaitApproval { .. }),
            "critical PriorityBased SOPs must gate, not auto-run"
        );
    }

    #[test]
    fn priority_based_normal_supervised() {
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::PriorityBased,
            SopPriority::Normal,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        // Normal + PriorityBased → Supervised → WaitApproval on step 1
        assert!(matches!(action, SopRunAction::WaitApproval { .. }));
    }

    #[test]
    fn requires_confirmation_overrides_auto() {
        let mut sop = test_sop("s1", SopExecutionMode::Auto, SopPriority::Critical);
        sop.steps[0].requires_confirmation = true;
        let mut engine = engine_with_sops(vec![sop]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        // Even in Auto mode, requires_confirmation forces WaitApproval
        assert!(matches!(action, SopRunAction::WaitApproval { .. }));
    }

    #[test]
    fn step_mode_can_tighten_auto_step() {
        let mut sop = test_sop("s1", SopExecutionMode::Auto, SopPriority::Normal);
        sop.steps[0].mode = Some(SopExecutionMode::StepByStep);
        let mut engine = engine_with_sops(vec![sop]);

        let action = engine.start_run("s1", manual_event()).unwrap();

        assert!(matches!(action, SopRunAction::WaitApproval { .. }));
    }

    #[test]
    fn step_mode_cannot_relax_step_by_step_step() {
        let mut sop = test_sop("s1", SopExecutionMode::StepByStep, SopPriority::Normal);
        sop.steps[0].mode = Some(SopExecutionMode::Auto);
        let mut engine = engine_with_sops(vec![sop]);

        let action = engine.start_run("s1", manual_event()).unwrap();

        assert!(
            matches!(action, SopRunAction::WaitApproval { .. }),
            "a step auto override must not relax the SOP's step_by_step gate, got {action:?}"
        );
    }

    #[test]
    fn out_of_band_required_prevents_step_auto_relaxing_gate() {
        let mut sop = test_sop("s1", SopExecutionMode::StepByStep, SopPriority::Normal);
        sop.steps[0].mode = Some(SopExecutionMode::Auto);
        let mut engine = engine_with_config_sops(
            SopConfig {
                approval_mode: zeroclaw_config::schema::ApprovalMode::OutOfBandRequired,
                ..SopConfig::default()
            },
            vec![sop],
        );

        let action = engine.start_run("s1", manual_event()).unwrap();

        assert!(matches!(action, SopRunAction::WaitApproval { .. }));
    }

    // ── Approve ─────────────────────────────────────────

    #[test]
    fn approve_transitions_to_execute() {
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Supervised,
            SopPriority::Normal,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        // Run should be WaitingApproval
        let run = engine.active_runs().get(&run_id).unwrap();
        assert_eq!(run.status, SopRunStatus::WaitingApproval);

        // Approve
        let action = approve_gate_cli(&mut engine, &run_id);
        assert!(matches!(action, SopRunAction::ExecuteStep { .. }));

        let run = engine.active_runs().get(&run_id).unwrap();
        assert_eq!(run.status, SopRunStatus::Running);
    }

    #[test]
    fn approve_non_waiting_fails() {
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        assert!(engine.approve_step(&run_id).is_err());
    }

    #[test]
    fn step_auto_override_cannot_defeat_supervised_step_one_gate() {
        let mut sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        sop.steps[0].mode = Some(SopExecutionMode::Auto);
        let mut engine = engine_with_sops(vec![sop]);

        let action = engine.start_run("s1", manual_event()).unwrap();
        assert!(
            matches!(action, SopRunAction::WaitApproval { .. }),
            "supervised SOP must gate step 1 even when the step overrides mode to auto, got {action:?}"
        );
        let run_id = extract_run_id(&action).to_string();
        assert_eq!(
            engine.active_runs().get(&run_id).unwrap().status,
            SopRunStatus::WaitingApproval,
            "the run must park at the gate, not sit Running at step 1"
        );
    }

    // ── Advance step gate guard ─────────────────────────────
    //
    // A driver calling `sop_advance` while a run is parked at an external
    // gate (WaitingApproval or PausedCheckpoint) used to be allowed to
    // fabricate a Completed step result, record it, and dispatch the next
    // step — silently bypassing the approval flow or the deterministic
    // checkpoint resume. `advance_step` now refuses those calls.

    #[test]
    fn advance_step_rejects_waiting_approval_run() {
        // requires_confirmation forces the run to WaitApproval on step 1.
        let mut sop = test_sop("s1", SopExecutionMode::Auto, SopPriority::Critical);
        sop.steps[0].requires_confirmation = true;
        let mut engine = engine_with_sops(vec![sop]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        // Sanity: run is parked at the gate.
        let run = engine.active_runs().get(&run_id).unwrap();
        assert_eq!(run.status, SopRunStatus::WaitingApproval);
        let step_results_before = run.step_results.len();

        // Driver tries to fabricate success for the gated step.
        let err = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Completed,
                    output: "fabricated".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap_err();

        // Error must point at the gate, not the run id.
        assert!(
            err.to_string().contains("WaitingApproval"),
            "rejection should mention the gate status, got: {err}"
        );

        // The run state must be unchanged: still WaitingApproval, no
        // phantom step result recorded, no next step dispatched.
        let run = engine.active_runs().get(&run_id).unwrap();
        assert_eq!(run.status, SopRunStatus::WaitingApproval);
        assert_eq!(run.step_results.len(), step_results_before);
    }

    #[test]
    fn advance_step_rejects_paused_checkpoint_run() {
        // A deterministic SOP with a Checkpoint step pauses the run in
        // PausedCheckpoint after step 1 completes. Driving `sop_advance`
        // directly must be rejected — the only legitimate resume path is
        // `approve_step`.
        let mut engine = engine_with_sops(vec![deterministic_sop("det-cp")]);
        let action = engine.start_run("det-cp", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        // Advance through step 1 (Execute) to reach the checkpoint.
        engine
            .advance_deterministic_step(&run_id, serde_json::json!({"ok": true}), None)
            .unwrap();
        let run = engine.get_run(&run_id).unwrap();
        assert_eq!(run.status, SopRunStatus::PausedCheckpoint);

        // Driver tries to fabricate completion of the checkpoint step.
        let err = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 2,
                    status: SopStepStatus::Completed,
                    output: "fabricated".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap_err();

        assert!(
            err.to_string().contains("PausedCheckpoint"),
            "rejection should mention the gate status, got: {err}"
        );

        // The run must still be parked at the checkpoint, not advanced
        // past it.
        let run = engine.get_run(&run_id).unwrap();
        assert_eq!(run.status, SopRunStatus::PausedCheckpoint);
    }

    #[test]
    fn advance_step_still_works_for_running_run() {
        // Control case: a non-paused run must still be drivable through
        // sop_advance. Without this case, the new guard could be hiding
        // a regression on the happy path.
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Completed,
                    output: "done".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();

        assert!(matches!(action, SopRunAction::ExecuteStep { .. }));
    }

    // ── Context formatting ──────────────────────────────

    #[test]
    fn step_context_includes_sop_name_and_step() {
        let sop = test_sop(
            "pump-shutdown",
            SopExecutionMode::Auto,
            SopPriority::Critical,
        );
        let run = SopRun {
            run_id: "run-001".into(),
            sop_name: "pump-shutdown".into(),
            initiating_agent: None,
            memory_owner: None,
            trigger_event: manual_event(),
            frame_marker_id: "marker-001".into(),
            status: SopRunStatus::Running,
            current_step: 1,
            total_steps: 2,
            started_at: now_iso8601(),
            completed_at: None,
            failure_reason: None,
            step_results: Vec::new(),
            waiting_since: None,
            llm_calls_saved: 0,
            revision: 0,
            revision_base: 0,
            decided_mode: None,
            decisions: std::collections::BTreeMap::new(),
        };
        let ctx = format_step_context(&sop, &run, &sop.steps[0], &SopConfig::default());
        assert!(ctx.contains("pump-shutdown"));
        assert!(ctx.contains("Step 1 of 2"));
        assert!(ctx.contains("Step one"));
    }

    /// Tool-context retention recognises a step prompt by the shape this
    /// function writes, so the two must agree, whatever the SOP is named.
    #[test]
    fn step_context_is_recognised_as_a_step_prompt_for_any_name() {
        for name in ["pump-shutdown", "Deploy\nproduction", "Deploy [eu] (run x)"] {
            let mut sop = test_sop(name, SopExecutionMode::Auto, SopPriority::Critical);
            sop.name = name.to_string();
            let run = SopRun {
                run_id: "run-001".into(),
                sop_name: name.into(),
                initiating_agent: None,
                memory_owner: None,
                trigger_event: manual_event(),
                frame_marker_id: "marker-001".into(),
                status: SopRunStatus::Running,
                current_step: 1,
                total_steps: 2,
                started_at: now_iso8601(),
                completed_at: None,
                failure_reason: None,
                step_results: Vec::new(),
                waiting_since: None,
                llm_calls_saved: 0,
                revision: 0,
                revision_base: 0,
                decided_mode: None,
                decisions: std::collections::BTreeMap::new(),
            };
            let ctx = format_step_context(&sop, &run, &sop.steps[0], &SopConfig::default());
            assert!(
                crate::agent::history_trim::is_sop_step_prompt(&ctx),
                "step prompt for {name:?} must be recognised: {ctx:?}"
            );
        }
    }

    // ── Get run (active + finished) ─────────────────────

    #[test]
    fn get_run_finds_active_and_finished() {
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        // Active
        assert!(engine.get_run(&run_id).is_some());
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::Running
        );

        // Complete
        engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Completed,
                    output: "ok".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();
        engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 2,
                    status: SopStepStatus::Completed,
                    output: "ok".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();

        // Now finished — still findable
        assert!(engine.get_run(&run_id).is_some());
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::Completed
        );

        // Unknown
        assert!(engine.get_run("nonexistent").is_none());
    }

    // ── ISO-8601 helpers ────────────────────────────────

    #[test]
    fn iso8601_roundtrip() {
        let ts = now_iso8601();
        let secs = parse_iso8601_secs(&ts);
        assert!(secs.is_some());
        // Should be close to current time
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(now.abs_diff(secs.unwrap()) < 2);
    }

    #[test]
    fn parse_known_timestamp() {
        // 2026-01-01T00:00:00Z
        let secs = parse_iso8601_secs("2026-01-01T00:00:00Z").unwrap();
        // Jan 1 2026 = 20454 days since epoch * 86400
        assert_eq!(secs, 20454 * 86400);
    }

    // ── Approval timeout ─────────────────────────────────

    #[test]
    fn timeout_escalates_critical_no_self_approve() {
        // [SEC-FLIP] Under the default fail-closed Escalate, a Critical/High SOP
        // that times out is NO LONGER auto-approved: it stays WaitingApproval and a
        // gate_escalated ledger row is recorded. (Was: timeout_auto_approves_critical.)
        let mut engine = SopEngine::new(SopConfig {
            approval_timeout_secs: 1,
            ..SopConfig::default()
        });
        engine.set_sops_for_test(vec![test_sop(
            "s1",
            SopExecutionMode::Supervised,
            SopPriority::Critical,
        )]);

        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        assert!(matches!(action, SopRunAction::WaitApproval { .. }));

        let run = engine.active_runs.get_mut(&run_id).unwrap();
        run.waiting_since = Some("2020-01-01T00:00:00Z".into());

        let actions = engine.check_approval_timeouts();
        assert!(actions.is_empty(), "escalate produces no resumed action");
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::WaitingApproval,
            "critical run stays gated under fail-closed escalate"
        );
        assert!(
            engine
                .run_events(&run_id)
                .unwrap()
                .iter()
                .any(|ev| ev.kind == "gate_escalated"),
            "escalation is recorded in the ledger"
        );
    }

    #[test]
    fn timeout_escalation_without_distinct_route_resurfaces_request_route() {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let adapter = std::sync::Arc::new(RecordingRouteAdapter {
            calls: calls.clone(),
        });
        let mut engine = policied_supervised_engine(Some("discord.ops:123456789"), adapter);
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        assert!(matches!(action, SopRunAction::WaitApproval { .. }));
        calls.lock().unwrap().clear();

        crate::sop::approval::timeout::apply_timeout_action(
            &mut engine,
            &run_id,
            zeroclaw_config::schema::ApprovalTimeoutAction::Escalate,
        );

        assert_eq!(
            calls.lock().unwrap().as_slice(),
            [(
                crate::sop::approval::ApprovalNoticeKind::Escalation,
                "discord.ops:123456789".to_string(),
                run_id,
                "s1".to_string(),
                1
            )],
            "an unset escalation_route must re-surface the gate to request_route"
        );
    }

    #[test]
    fn maintenance_tick_fires_fail_closed_timeout() {
        // The daemon maintenance tick drives check_approval_timeouts. An overdue gate
        // under the default fail-closed Escalate stays WaitingApproval (no
        // self-approve) and the escalation is recorded; the summary counts it.
        let mut engine = SopEngine::new(SopConfig {
            approval_timeout_secs: 1,
            ..SopConfig::default()
        });
        engine.set_sops_for_test(vec![test_sop(
            "s1",
            SopExecutionMode::Supervised,
            SopPriority::Normal,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        // Force the gate overdue.
        engine.active_runs.get_mut(&run_id).unwrap().waiting_since =
            Some("2020-01-01T00:00:00Z".into());

        let summary = engine.run_maintenance_tick();

        assert!(
            !summary.is_empty(),
            "an overdue gate makes the pass non-empty"
        );
        assert_eq!(summary.timed_out, 1, "the overdue gate timed out");
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::WaitingApproval,
            "fail-closed escalate keeps the gate open, never self-approves"
        );
        assert!(
            engine
                .run_events(&run_id)
                .unwrap()
                .iter()
                .any(|ev| ev.kind == "gate_escalated"),
            "the tick recorded the escalation in the ledger"
        );
    }

    #[test]
    fn maintenance_tick_is_a_noop_when_nothing_is_due() {
        let mut engine = SopEngine::new(SopConfig::default());
        engine.set_sops_for_test(vec![test_sop(
            "s1",
            SopExecutionMode::Supervised,
            SopPriority::Normal,
        )]);
        // No runs started -> nothing to time out, reap, or prune.
        let summary = engine.run_maintenance_tick();
        assert!(summary.is_empty(), "a quiet tick is a no-op");
        assert_eq!(summary.timed_out, 0);
        assert_eq!(summary.reaped_claims, 0);
        assert_eq!(summary.pruned_runs, 0);
    }

    #[test]
    fn timeout_cancel_finishes_run() {
        let mut engine = SopEngine::new(SopConfig {
            approval_timeout_secs: 1,
            approval_timeout_action: zeroclaw_config::schema::ApprovalTimeoutAction::Cancel,
            ..SopConfig::default()
        });
        engine.set_sops_for_test(vec![test_sop(
            "s1",
            SopExecutionMode::Supervised,
            SopPriority::Normal,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        engine.active_runs.get_mut(&run_id).unwrap().waiting_since =
            Some("2020-01-01T00:00:00Z".into());

        let actions = engine.check_approval_timeouts();
        assert_eq!(actions.len(), 1);
        assert!(
            matches!(actions[0], SopRunAction::Cancelled { .. }),
            "the action must report the cancellation it stored, got {:?}",
            actions[0]
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::Cancelled,
            "cancel terminates the run (retained as a terminal record)"
        );
    }

    #[test]
    fn timeout_cancel_terminal_failure_does_not_write_timeout_event() {
        let store = std::sync::Arc::new(FailingAppendStore {
            inner: InMemoryRunStore::new(),
            fail: std::sync::atomic::AtomicBool::new(false),
            fail_save: std::sync::atomic::AtomicBool::new(false),
            fail_finish: std::sync::atomic::AtomicBool::new(false),
        });
        let mut engine = SopEngine::new(SopConfig {
            approval_timeout_secs: 1,
            approval_timeout_action: zeroclaw_config::schema::ApprovalTimeoutAction::Cancel,
            ..SopConfig::default()
        })
        .with_store(store.clone());
        engine.set_sops_for_test(vec![test_sop(
            "s1",
            SopExecutionMode::Supervised,
            SopPriority::Normal,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        engine.active_runs.get_mut(&run_id).unwrap().waiting_since =
            Some("2020-01-01T00:00:00Z".into());

        store
            .fail_finish
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let actions = engine.check_approval_timeouts();

        assert!(
            actions.is_empty(),
            "failed cancel persistence retries later"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::WaitingApproval,
            "the gate stays waiting when terminal persistence fails"
        );
        assert!(
            !engine
                .run_events(&run_id)
                .unwrap()
                .iter()
                .any(|ev| ev.kind == "gate_timed_out"),
            "timeout cancel must not write a ledger row without terminal state"
        );
    }

    #[test]
    fn timeout_escalate_save_failure_does_not_write_escalation_event() {
        let store = std::sync::Arc::new(FailingAppendStore {
            inner: InMemoryRunStore::new(),
            fail: std::sync::atomic::AtomicBool::new(false),
            fail_save: std::sync::atomic::AtomicBool::new(false),
            fail_finish: std::sync::atomic::AtomicBool::new(false),
        });
        let mut engine = SopEngine::new(SopConfig {
            approval_timeout_secs: 1,
            ..SopConfig::default()
        })
        .with_store(store.clone());
        engine.set_sops_for_test(vec![test_sop(
            "s1",
            SopExecutionMode::Supervised,
            SopPriority::Normal,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        let overdue = "2020-01-01T00:00:00Z".to_string();
        engine.active_runs.get_mut(&run_id).unwrap().waiting_since = Some(overdue.clone());

        store
            .fail_save
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let actions = engine.check_approval_timeouts();

        assert!(
            actions.is_empty(),
            "failed escalation persistence retries later"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::WaitingApproval,
            "the gate stays waiting when restamp persistence fails"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().waiting_since.as_deref(),
            Some(overdue.as_str()),
            "failed escalation persistence rolls back the in-memory restamp"
        );
        assert!(
            !engine
                .run_events(&run_id)
                .unwrap()
                .iter()
                .any(|ev| ev.kind == "gate_escalated"),
            "timeout escalate must not write a ledger row without the restamp"
        );
    }

    #[test]
    fn timeout_auto_approve_legacy_resumes() {
        // The legacy fail-open behavior is reachable ONLY via the explicit opt-in.
        let mut engine = SopEngine::new(SopConfig {
            approval_timeout_secs: 1,
            approval_timeout_action: zeroclaw_config::schema::ApprovalTimeoutAction::AutoApprove,
            ..SopConfig::default()
        });
        engine.set_sops_for_test(vec![test_sop(
            "s1",
            SopExecutionMode::Supervised,
            SopPriority::Critical,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        engine.active_runs.get_mut(&run_id).unwrap().waiting_since =
            Some("2020-01-01T00:00:00Z".into());

        let actions = engine.check_approval_timeouts();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], SopRunAction::ExecuteStep { .. }));
    }

    #[test]
    fn escalate_never_self_approves_any_priority() {
        // [SEC-FLIP] guard: under the default action, NO priority auto-approves.
        for priority in [
            SopPriority::Critical,
            SopPriority::High,
            SopPriority::Normal,
            SopPriority::Low,
        ] {
            let mut engine = SopEngine::new(SopConfig {
                approval_timeout_secs: 1,
                ..SopConfig::default()
            });
            engine.set_sops_for_test(vec![test_sop("s1", SopExecutionMode::Supervised, priority)]);
            let action = engine.start_run("s1", manual_event()).unwrap();
            let run_id = extract_run_id(&action).to_string();
            engine.active_runs.get_mut(&run_id).unwrap().waiting_since =
                Some("2020-01-01T00:00:00Z".into());

            let actions = engine.check_approval_timeouts();
            assert!(
                actions.is_empty(),
                "priority {priority:?} must not self-approve under fail-closed default"
            );
            assert_eq!(
                engine.get_run(&run_id).unwrap().status,
                SopRunStatus::WaitingApproval
            );
        }
    }

    #[test]
    fn timeout_does_not_auto_approve_normal() {
        let mut engine = SopEngine::new(SopConfig {
            approval_timeout_secs: 1,
            ..SopConfig::default()
        });
        engine.set_sops_for_test(vec![test_sop(
            "s1",
            SopExecutionMode::Supervised,
            SopPriority::Normal,
        )]);

        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        // Backdate waiting_since
        let run = engine.active_runs.get_mut(&run_id).unwrap();
        run.waiting_since = Some("2020-01-01T00:00:00Z".into());

        // Normal priority → no auto-approve
        let actions = engine.check_approval_timeouts();
        assert!(actions.is_empty());
        // Run should still be WaitingApproval
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::WaitingApproval
        );
    }

    #[test]
    fn timeout_zero_disables_check() {
        let mut engine = SopEngine::new(SopConfig {
            approval_timeout_secs: 0,
            ..SopConfig::default()
        });
        engine.set_sops_for_test(vec![test_sop(
            "s1",
            SopExecutionMode::Supervised,
            SopPriority::Critical,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let run = engine.active_runs.get_mut(&run_id).unwrap();
        run.waiting_since = Some("2020-01-01T00:00:00Z".into());

        let actions = engine.check_approval_timeouts();
        assert!(actions.is_empty());
    }

    #[test]
    fn waiting_since_set_on_wait_approval() {
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Supervised,
            SopPriority::Normal,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let run = engine.get_run(&run_id).unwrap();
        assert_eq!(run.status, SopRunStatus::WaitingApproval);
        assert!(run.waiting_since.is_some());
    }

    // ── A1: HITL admission (parked runs release their exec slot) ──────

    #[test]
    fn parked_approval_run_releases_exec_slot() {
        // A run parked at a HITL approval must release its exec claim so a second
        // trigger for the same SOP (max_concurrent = 1) is admitted, not dropped.
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let mut sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        sop.max_concurrent = 1;
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());

        let a1 = engine.start_run("s1", manual_event()).unwrap();
        let run1 = extract_run_id(&a1).to_string();
        assert_eq!(
            engine.get_run(&run1).unwrap().status,
            SopRunStatus::WaitingApproval
        );
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (0, 0),
            "a parked approval run must not hold an exec claim"
        );
        assert!(
            engine.can_start("s1"),
            "the freed slot admits the next trigger"
        );

        // Second trigger admits (pre-A1 this was dropped on concurrency) and parks too.
        let a2 = engine.start_run("s1", manual_event()).unwrap();
        let run2 = extract_run_id(&a2).to_string();
        assert_ne!(run1, run2);
        assert_eq!(
            engine.get_run(&run2).unwrap().status,
            SopRunStatus::WaitingApproval
        );
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (0, 0),
            "both parked runs hold no exec claim"
        );
    }

    #[test]
    fn resume_reacquires_exec_slot() {
        // Approving a parked run re-establishes its exec claim so it counts against
        // concurrency again while it finishes executing.
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());

        let a = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&a).to_string();
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (0, 0),
            "parked before approval: no exec claim"
        );

        let _ = approve_gate_cli(&mut engine, &run_id);
        assert_eq!(
            store.claim_counts("s1").unwrap().1,
            1,
            "an approved+resumed run re-acquires its exec claim"
        );
    }

    #[test]
    fn resume_admission_enforces_per_sop_concurrency_cap() {
        // Reviewer scenario: with `max_concurrent = 1` and the default unbounded pending
        // pool, many runs can park (each releasing its slot), then approving them all must
        // NOT let them all resume at once. Capped resume: the first resumes; the rest are
        // refused at capacity (`DeferredAtCapacity`) and stay parked, re-resolvable.
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let mut sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        sop.max_concurrent = 1;
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());

        // Two runs park in sequence (the first frees its slot on park, so the second admits).
        let a = engine.start_run("s1", manual_event()).unwrap();
        let id_a = extract_run_id(&a).to_string();
        assert!(
            matches!(a, SopRunAction::WaitApproval { .. }),
            "run A parks: {a:?}"
        );
        let b = engine.start_run("s1", manual_event()).unwrap();
        let id_b = extract_run_id(&b).to_string();
        assert!(
            matches!(b, SopRunAction::WaitApproval { .. }),
            "run B parks too: {b:?}"
        );
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (0, 0),
            "both parked: no exec claim held"
        );

        // Approve A: it resumes into the single free slot.
        let out_a = engine
            .resolve_gate(
                &id_a,
                ApprovalDecision::Approve,
                ApprovalPrincipal::cli(None),
            )
            .unwrap();
        assert!(out_a.is_resumed(), "A resumes: {out_a:?}");
        assert_eq!(
            store.claim_counts("s1").unwrap().0,
            1,
            "A holds the one exec slot"
        );

        // Approve B: the slot is taken, so B must defer at capacity - never oversubscribe.
        let out_b = engine
            .resolve_gate(
                &id_b,
                ApprovalDecision::Approve,
                ApprovalPrincipal::cli(None),
            )
            .unwrap();
        assert!(
            matches!(out_b, ResolveOutcome::DeferredAtCapacity),
            "B is refused at capacity, not oversubscribed: {out_b:?}"
        );
        assert_eq!(
            store.claim_counts("s1").unwrap().0,
            1,
            "still exactly one exec slot in use, not two"
        );
        assert!(
            matches!(engine.gate_state(&id_b), GateState::Waiting { .. }),
            "B stays WaitingApproval, re-resolvable"
        );
    }

    #[test]
    fn resume_admission_enforces_global_concurrency_cap() {
        // The global `max_concurrent_total` is enforced on resume too: two DIFFERENT SOPs
        // (each `max_concurrent = 1`) share a global cap of 1. Both park; approving both
        // resumes only the first - the second defers at capacity.
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let mut s1 = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        s1.max_concurrent = 1;
        let mut s2 = test_sop("s2", SopExecutionMode::Supervised, SopPriority::Normal);
        s2.max_concurrent = 1;
        let cfg = SopConfig {
            max_concurrent_total: 1,
            ..SopConfig::default()
        };
        let mut engine = engine_with_config_sops(cfg, vec![s1, s2]).with_store(store.clone());

        let a = engine.start_run("s1", manual_event()).unwrap();
        let id_a = extract_run_id(&a).to_string();
        let b = engine.start_run("s2", manual_event()).unwrap();
        let id_b = extract_run_id(&b).to_string();
        assert!(
            matches!(a, SopRunAction::WaitApproval { .. })
                && matches!(b, SopRunAction::WaitApproval { .. }),
            "both runs park for approval"
        );

        let out_a = engine
            .resolve_gate(
                &id_a,
                ApprovalDecision::Approve,
                ApprovalPrincipal::cli(None),
            )
            .unwrap();
        assert!(
            out_a.is_resumed(),
            "the first resumes into the one global slot"
        );
        let out_b = engine
            .resolve_gate(
                &id_b,
                ApprovalDecision::Approve,
                ApprovalPrincipal::cli(None),
            )
            .unwrap();
        assert!(
            matches!(out_b, ResolveOutcome::DeferredAtCapacity),
            "the global cap refuses the second resume: {out_b:?}"
        );
        assert_eq!(
            store.claim_counts("s2").unwrap().1,
            1,
            "exactly one exec slot in use globally, not two"
        );
    }

    #[test]
    fn checkpoint_resume_enforces_concurrency_cap() {
        // The cap applies to the checkpoint-resume path (`approve_step`) too, via the same
        // reacquire chokepoint. Two deterministic runs park at a checkpoint (each frees its
        // slot); approving both resumes only the first - the second is refused at capacity
        // with the typed backpressure marker, and stays paused.
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let mut sop = deterministic_sop("det-cp");
        sop.max_concurrent = 1;
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());

        let a = engine.start_run("det-cp", manual_event()).unwrap();
        let id_a = extract_run_id(&a).to_string();
        engine
            .advance_deterministic_step(&id_a, serde_json::json!("a1"), None)
            .unwrap();
        assert_eq!(
            engine.get_run(&id_a).unwrap().status,
            SopRunStatus::PausedCheckpoint
        );
        let b = engine.start_run("det-cp", manual_event()).unwrap();
        let id_b = extract_run_id(&b).to_string();
        engine
            .advance_deterministic_step(&id_b, serde_json::json!("b1"), None)
            .unwrap();
        assert_eq!(
            engine.get_run(&id_b).unwrap().status,
            SopRunStatus::PausedCheckpoint
        );
        assert_eq!(
            store.claim_counts("det-cp").unwrap(),
            (0, 0),
            "both parked at the checkpoint: no exec claim held"
        );

        engine.approve_step(&id_a).unwrap();
        assert_eq!(
            store.claim_counts("det-cp").unwrap().0,
            1,
            "A holds the one slot after resuming"
        );

        let err = engine
            .approve_step(&id_b)
            .expect_err("B's checkpoint resume must be refused at capacity");
        assert!(
            err_is_resume_at_capacity(&err),
            "the refusal is typed capacity backpressure, not a fault: {err}"
        );
        assert_eq!(
            engine.get_run(&id_b).unwrap().status,
            SopRunStatus::PausedCheckpoint,
            "B stays paused at the checkpoint, re-resolvable"
        );
        assert_eq!(
            store.claim_counts("det-cp").unwrap().0,
            1,
            "still exactly one slot in use, not two"
        );
    }

    #[test]
    fn sqlite_daemon_restart_resumes_parked_run_and_enforces_cap() {
        // Near-live boundary evidence: with a REAL file-backed SQLite store, runs parked for
        // approval survive a daemon "restart" (a fresh engine over the same DB), restore
        // holding no exec slot, and the resume concurrency cap holds ACROSS the restart -
        // exercising the durable status round-trip plus capped `reacquire_claim_on_resume`.
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sop.db");

        // Boot 1: park two runs of a max_concurrent=1 SOP, then shut down.
        let (id_a, id_b);
        {
            let store =
                std::sync::Arc::new(crate::sop::store::sqlite::SqliteRunStore::open(&db).unwrap());
            let mut sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
            sop.max_concurrent = 1;
            let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
            let a = engine.start_run("s1", manual_event()).unwrap();
            id_a = extract_run_id(&a).to_string();
            let b = engine.start_run("s1", manual_event()).unwrap();
            id_b = extract_run_id(&b).to_string();
            assert!(
                matches!(a, SopRunAction::WaitApproval { .. })
                    && matches!(b, SopRunAction::WaitApproval { .. }),
                "both runs park for approval"
            );
            assert_eq!(
                store.claim_counts("s1").unwrap(),
                (0, 0),
                "parked runs hold no exec slot (durably)"
            );
        }

        // Boot 2: restart over the SAME DB, restore, then approve both.
        {
            let store =
                std::sync::Arc::new(crate::sop::store::sqlite::SqliteRunStore::open(&db).unwrap());
            let mut sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
            sop.max_concurrent = 1;
            let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
            engine.restore_runs();
            assert_eq!(
                engine.get_run(&id_a).map(|r| r.status),
                Some(SopRunStatus::WaitingApproval),
                "run A restored WaitingApproval after restart"
            );
            assert_eq!(
                engine.get_run(&id_b).map(|r| r.status),
                Some(SopRunStatus::WaitingApproval),
                "run B restored WaitingApproval after restart"
            );
            assert_eq!(
                store.claim_counts("s1").unwrap(),
                (0, 0),
                "restored parked runs hold no exec claim"
            );

            // Approve A: resumes into the free slot. Approve B: refused at capacity - the cap
            // holds across the restart boundary.
            let out_a = engine
                .resolve_gate(
                    &id_a,
                    ApprovalDecision::Approve,
                    ApprovalPrincipal::cli(None),
                )
                .unwrap();
            assert!(out_a.is_resumed(), "A resumes after restart: {out_a:?}");
            let out_b = engine
                .resolve_gate(
                    &id_b,
                    ApprovalDecision::Approve,
                    ApprovalPrincipal::cli(None),
                )
                .unwrap();
            assert!(
                matches!(out_b, ResolveOutcome::DeferredAtCapacity),
                "the resume cap holds across restart: B is refused at capacity: {out_b:?}"
            );
            assert_eq!(
                store.claim_counts("s1").unwrap().0,
                1,
                "exactly one exec slot in use after restart + resume, not two"
            );
        }
    }

    #[test]
    fn rollback_activated_run_durably_cancels_a_parked_sibling() {
        // 2b atomic-rollback: a sibling that PARKED (persisted) during activation and is then
        // rolled back (because a later sibling failed to activate) must be durably CANCELLED,
        // not merely dropped in memory - otherwise `restore_runs` reconstructs an orphaned
        // parked run after a restart, duplicating a delivery that was deferred + requeued.
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Supervised,
            SopPriority::Normal,
        )])
        .with_store(store.clone());
        // A sibling that activated and PARKED at its step-1 approval gate (persisted).
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        assert!(matches!(action, SopRunAction::WaitApproval { .. }));
        assert!(
            store
                .load_active_runs()
                .unwrap()
                .iter()
                .any(|r| r.run.run_id == run_id),
            "the parked sibling is durable before rollback"
        );

        // Roll it back, as the atomic batch does when a later sibling's activation fails.
        engine.rollback_activated_run(&run_id).unwrap();
        assert!(
            engine.get_run(&run_id).is_none(),
            "the rolled-back sibling is dropped in memory"
        );
        // The durable row is now terminal Cancelled, not an active parked run.
        assert!(
            store
                .load_active_runs()
                .unwrap()
                .iter()
                .all(|r| r.run.run_id != run_id),
            "the rolled-back parked sibling is no longer a durable ACTIVE run"
        );

        // A restart must NOT resurrect it as a LIVE parked run (the post-requeue duplicate);
        // at most it appears as terminal history.
        let mut fresh = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Supervised,
            SopPriority::Normal,
        )])
        .with_store(store.clone());
        fresh.restore_runs();
        let restored = fresh.get_run(&run_id).map(|r| r.status);
        assert!(
            restored.is_none() || restored == Some(SopRunStatus::Cancelled),
            "restart must not resurrect the rolled-back sibling as a live parked run (got {restored:?})"
        );
    }

    /// An executing sibling saved its first snapshot before the rollback, so the
    /// engine noted a revision for it. The run is gone afterwards and nothing
    /// else would clear that entry; a run the engine still holds keeps its own.
    #[test]
    fn rollback_activated_run_forgets_an_executing_siblings_revision() {
        let mut engine = engine_with_sops(vec![
            test_sop("rolled-back", SopExecutionMode::Auto, SopPriority::Normal),
            test_sop("still-held", SopExecutionMode::Auto, SopPriority::Normal),
        ]);
        let action = engine.start_run("rolled-back", manual_event()).unwrap();
        assert!(matches!(action, SopRunAction::ExecuteStep { .. }));
        let run_id = extract_run_id(&action).to_string();
        let action = engine.start_run("still-held", manual_event()).unwrap();
        let held_run_id = extract_run_id(&action).to_string();
        assert!(
            engine.run_revisions.lock().contains_key(&run_id),
            "the sibling's first dispatch noted a revision"
        );

        engine.rollback_activated_run(&run_id).unwrap();

        assert!(engine.get_run(&run_id).is_none());
        assert_eq!(
            engine.run_revisions.lock().keys().collect::<Vec<_>>(),
            vec![&held_run_id],
            "only the run the engine still holds may keep a revision"
        );
    }

    /// The retry owns the original cancellation record, so a failed write
    /// must not leave a revision or an actionable approval in the engine.
    #[test]
    fn rollback_activated_run_forgets_a_parked_siblings_revision_on_a_failed_cancel() {
        let store = Arc::new(FailFirstFinishStore::new());
        let mut engine = engine_with_sops(vec![
            test_sop(
                "rolled-back",
                SopExecutionMode::Supervised,
                SopPriority::Normal,
            ),
            test_sop(
                "still-held",
                SopExecutionMode::Supervised,
                SopPriority::Normal,
            ),
        ])
        .with_store(store.clone());
        let action = engine.start_run("rolled-back", manual_event()).unwrap();
        assert!(matches!(action, SopRunAction::WaitApproval { .. }));
        let run_id = extract_run_id(&action).to_string();
        let action = engine.start_run("still-held", manual_event()).unwrap();
        let held_run_id = extract_run_id(&action).to_string();
        assert!(
            engine.run_revisions.lock().contains_key(&run_id),
            "the sibling's park snapshot noted a revision"
        );

        engine.rollback_activated_run(&run_id).unwrap_err();

        assert!(engine.get_run(&run_id).is_none());
        assert!(
            store
                .load_active_runs()
                .unwrap()
                .iter()
                .any(|r| r.run.run_id == run_id),
            "the injected failure kept the cancel write out of the store"
        );
        assert_eq!(
            engine.run_revisions.lock().keys().collect::<Vec<_>>(),
            vec![&held_run_id],
            "only the run the engine still holds may keep a revision"
        );
        assert_eq!(engine.run_maintenance_tick().settled_orphaned_runs, 1);
        assert_eq!(
            store.load_run(&run_id).unwrap().unwrap().run.status,
            SopRunStatus::Cancelled
        );
    }

    #[test]
    fn rollback_activated_run_blocks_restored_approvals_until_cancellation_settles() {
        use zeroclaw_config::schema::ApprovalTimeoutAction;

        for action in [
            ApprovalTimeoutAction::Escalate,
            ApprovalTimeoutAction::AutoApprove,
        ] {
            let store = Arc::new(FailFirstFinishStore::new());
            let sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
            let mut engine = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
            let parked = engine.start_run("s1", manual_event()).unwrap();
            let run_id = extract_run_id(&parked);
            engine.active_runs.get_mut(run_id).unwrap().waiting_since =
                Some("2020-01-01T00:00:00Z".into());
            engine.persist_active(run_id);
            engine.rollback_activated_run(run_id).unwrap_err();

            // Reload restores the expired gate before it inherits the failed write.
            let queue = engine.orphaned_run_settlement_queue();
            let mut fresh = engine_with_config_sops(
                SopConfig {
                    approval_timeout_secs: 1,
                    approval_timeout_action: action,
                    ..SopConfig::default()
                },
                vec![sop],
            )
            .with_store(store.clone());
            fresh.restore_runs();
            assert_eq!(fresh.overdue_waiting_run_ids(), [run_id]);
            fresh.adopt_orphaned_run_settlement_queue(queue);

            store
                .fail_next_finish
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let tick = fresh.run_maintenance_tick();
            assert_eq!(tick.timed_out, 0);
            assert!(tick.timeout_actions.is_empty());
            assert!(fresh.has_pending_orphan_settlement(run_id));
            assert!(matches!(fresh.gate_state(run_id), GateState::NotApplicable));
            assert!(
                fresh
                    .resolve_via_broker(
                        run_id,
                        ApprovalDecision::Approve,
                        ApprovalPrincipal::cli(None),
                    )
                    .is_err()
            );

            assert_eq!(fresh.run_maintenance_tick().settled_orphaned_runs, 1);
            assert_eq!(
                store.load_run(run_id).unwrap().unwrap().run.status,
                SopRunStatus::Cancelled
            );
            assert!(fresh.active_runs().is_empty());
        }
    }

    #[test]
    fn rollback_activated_run_retries_only_its_own_revision() {
        for advance in [false, true] {
            let store = Arc::new(FailFirstFinishStore::new());
            let mut sop = test_sop("s1", SopExecutionMode::Auto, SopPriority::Normal);
            sop.admission_policy = SopAdmissionPolicy::Coalesce;
            let mut engine = engine_with_sops(vec![sop.clone()]).with_store(store.clone());
            let action = engine.start_run("s1", manual_event()).unwrap();
            let run_id = extract_run_id(&action);
            let mut row = store.load_run(run_id).unwrap().unwrap();

            engine.rollback_activated_run(run_id).unwrap_err();
            assert!(engine.get_run(run_id).is_none());
            assert!(engine.has_pending_orphan_settlement(run_id));
            assert_eq!(store.claim_counts("s1").unwrap(), (1, 1));
            assert!(matches!(
                engine.evaluate_admission("s1"),
                SopAdmission::Defer { .. }
            ));

            if advance {
                row.revision += 1;
                row.writer = Some("other".into());
                store.save_run(&row).unwrap();
            } else {
                // Reload restores the row before inheriting the retry queue.
                let queue = engine.orphaned_run_settlement_queue();
                engine = engine_with_sops(vec![sop]).with_store(store.clone());
                engine.restore_runs();
                engine.adopt_orphaned_run_settlement_queue(queue);
            }
            let tick = engine.run_maintenance_tick();
            assert!(!engine.has_pending_orphan_settlement(run_id));
            let stored = store.load_run(run_id).unwrap().unwrap();
            if advance {
                assert_eq!(tick.settled_orphaned_runs, 0);
                assert_eq!(stored.run.status, SopRunStatus::Running);
                assert_eq!(stored.writer, row.writer);
                assert_eq!(store.claim_counts("s1").unwrap(), (1, 1));
            } else {
                assert_eq!(tick.settled_orphaned_runs, 1);
                assert!(engine.active_runs().is_empty());
                assert_eq!(stored.run.status, SopRunStatus::Cancelled);
                assert_eq!(store.claim_counts("s1").unwrap(), (0, 0));
                assert!(matches!(
                    engine.evaluate_admission("s1"),
                    SopAdmission::Admit
                ));
            }
        }
    }

    /// The first write of a start is refused because the store holds a newer
    /// record of the run. Adopting that record notes its revision, and the
    /// rollback that follows must not leave the entry behind.
    #[test]
    fn failed_start_forgets_the_revision_its_refused_write_adopted() {
        let inner: Arc<dyn SopRunStore> = Arc::new(InMemoryRunStore::new());
        let lagging = Arc::new(LaggingLoadStore {
            inner: inner.clone(),
            lagged: parking_lot::Mutex::new(None),
        });
        let sop = test_sop("refused", SopExecutionMode::Auto, SopPriority::Normal);
        let mut engine = engine_with_sops(vec![sop.clone()]).with_store(lagging.clone());
        let reservation = engine.reserve_run_slot("refused").unwrap();
        let run_id = reservation.run_id.clone();

        // The store holds revision 5, but the read that stamps the first write
        // reports revision 0, so the store's revision guard refuses that write.
        let mut other_writer = engine_with_sops(vec![sop]);
        let action = other_writer.start_run("refused", manual_event()).unwrap();
        let mut run = other_writer.active_runs()[extract_run_id(&action)].clone();
        run.run_id = run_id.clone();
        let mut record = PersistedRun::new(run, now_iso8601(), SopTriggerSource::Manual);
        record.revision = 5;
        inner.save_run(&record).unwrap();
        record.revision = 0;
        *lagging.lagged.lock() = Some(record);

        let err = engine
            .activate_reserved_run(reservation, manual_event(), None, None)
            .unwrap_err();

        assert!(err_is_stale_run_copy(&err), "got {err}");
        assert!(engine.get_run(&run_id).is_none());
        assert!(
            engine.run_revisions.lock().is_empty(),
            "a run dropped by a failed start must leave no revision entry"
        );
    }

    #[test]
    fn restored_parked_run_holds_no_exec_claim() {
        // A parked run persisted before a restart must restore WITHOUT re-taking an
        // exec slot (it is waiting on a human, not executing), so the slot stays free
        // for a fresh trigger (max_concurrent = 1).
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let mut sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        sop.max_concurrent = 1;
        let now = now_iso8601();
        let parked = SopRun {
            run_id: "parked-1".to_string(),
            sop_name: "s1".to_string(),
            initiating_agent: None,
            memory_owner: None,
            trigger_event: manual_event(),
            frame_marker_id: "marker".to_string(),
            status: SopRunStatus::WaitingApproval,
            current_step: 1,
            total_steps: 2,
            started_at: now.clone(),
            completed_at: None,
            failure_reason: None,
            step_results: Vec::new(),
            waiting_since: Some(now.clone()),
            llm_calls_saved: 0,
            revision: 0,
            revision_base: 0,
            decided_mode: None,
            decisions: std::collections::BTreeMap::new(),
        };
        store
            .save_run(&PersistedRun::new(
                parked,
                now.clone(),
                SopTriggerSource::Manual,
            ))
            .unwrap();

        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        engine.restore_runs();

        assert_eq!(
            engine.get_run("parked-1").unwrap().status,
            SopRunStatus::WaitingApproval,
            "the parked run is restored"
        );
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (0, 0),
            "a restored parked run holds no exec claim"
        );
        assert!(
            engine.can_start("s1"),
            "its slot stays free for a new trigger"
        );
    }

    #[test]
    fn restore_fails_closed_when_retention_inspection_errors() {
        // If inspecting the terminal-rollback retention marker ERRORS during
        // restore, we must fail CLOSED and KEEP the claim - a transient read failure must
        // not discard a claim the marker exists to preserve. (The prior code mapped the
        // error to `retained = false`, routing a legitimate marker into the release branch.)
        let store = std::sync::Arc::new(FailingSaveLeasedStore::healthy());
        // Seed a parked run whose current step has NO recorded result (a legitimate,
        // non-stale terminal-rollback marker) plus a retained claim for it.
        let now = now_iso8601();
        let parked = SopRun {
            run_id: "parked-1".to_string(),
            sop_name: "s1".to_string(),
            initiating_agent: None,
            memory_owner: None,
            trigger_event: manual_event(),
            frame_marker_id: "marker".to_string(),
            status: SopRunStatus::WaitingApproval,
            current_step: 1,
            total_steps: 2,
            started_at: now.clone(),
            completed_at: None,
            failure_reason: None,
            step_results: Vec::new(),
            waiting_since: Some(now.clone()),
            llm_calls_saved: 0,
            revision: 0,
            revision_base: 0,
            decided_mode: None,
            decisions: std::collections::BTreeMap::new(),
        };
        store
            .save_run(&PersistedRun::new(parked, now, SopTriggerSource::Manual))
            .unwrap();
        store.try_claim_run("parked-1", "s1", 1, 4).unwrap();
        store
            .mark_claim_retained_after_terminal_rollback("parked-1")
            .unwrap();
        assert_eq!(
            store.claim_counts("s1").unwrap().1,
            1,
            "seeded a retained terminal-rollback claim"
        );

        // Make the retention inspection fail during restore.
        store.set_fail_has_retained(true);
        let sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        engine.restore_runs();

        // Fail-closed: the claim is PRESERVED, not discarded, and the run is still restored.
        assert_eq!(
            store.claim_counts("s1").unwrap().1,
            1,
            "an inspection error must fail closed: the retained claim survives (not released)"
        );
        assert!(
            engine.get_run("parked-1").is_some(),
            "the parked run is still restored"
        );
    }

    #[test]
    fn restore_releases_stale_claim_for_parked_run() {
        // A durable store written before this change can carry a parked run PLUS a
        // live claim row. restore_runs must RELEASE that stale claim so the run does
        // not keep blocking a same-SOP admission (nor get its lease extended forever).
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let mut sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        sop.max_concurrent = 1;
        // Seed a live claim for the parked run (the old behavior kept it).
        assert!(
            store
                .try_claim_run("parked-1", "s1", 1, 4)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (1, 1),
            "seeded a stale claim"
        );
        let now = now_iso8601();
        let parked = SopRun {
            run_id: "parked-1".to_string(),
            sop_name: "s1".to_string(),
            initiating_agent: None,
            memory_owner: None,
            trigger_event: manual_event(),
            frame_marker_id: "marker".to_string(),
            status: SopRunStatus::WaitingApproval,
            current_step: 1,
            total_steps: 2,
            started_at: now.clone(),
            completed_at: None,
            failure_reason: None,
            step_results: Vec::new(),
            waiting_since: Some(now.clone()),
            llm_calls_saved: 0,
            revision: 0,
            revision_base: 0,
            decided_mode: None,
            decisions: std::collections::BTreeMap::new(),
        };
        store
            .save_run(&PersistedRun::new(
                parked,
                now.clone(),
                SopTriggerSource::Manual,
            ))
            .unwrap();

        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        engine.restore_runs();

        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (0, 0),
            "restore must release the parked run's stale claim"
        );
        assert!(
            engine.can_start("s1"),
            "the freed slot admits a new trigger after restart"
        );
    }

    /// Delegates to an in-memory store but can be flipped to fail claim acquisition
    /// (both the capped `try_claim_run` the resume reacquire now uses and the uncapped
    /// `renew_claim_for_restore`), to prove resume fails CLOSED when the claim store
    /// errors. Flipped ON only after the initial admit so `start_run` still succeeds.
    struct FailingReacquireStore {
        inner: InMemoryRunStore,
        fail_claim: std::sync::atomic::AtomicBool,
    }
    impl SopRunStore for FailingReacquireStore {
        fn save_run(&self, r: &PersistedRun) -> Result<(), StoreError> {
            self.inner.save_run(r)
        }
        fn save_run_with_event(
            &self,
            r: &PersistedRun,
            e: &SopEventRecord,
        ) -> Result<u64, StoreError> {
            self.inner.save_run_with_event(r, e)
        }
        fn finish_run(&self, id: &str, t: &PersistedRun) -> Result<(), StoreError> {
            self.inner.finish_run(id, t)
        }
        fn finish_run_with_event(
            &self,
            id: &str,
            t: &PersistedRun,
            e: &SopEventRecord,
        ) -> Result<u64, StoreError> {
            self.inner.finish_run_with_event(id, t, e)
        }
        fn load_terminal_runs(
            &self,
            _limit: usize,
        ) -> Result<Vec<crate::sop::store::PersistedRun>, crate::sop::store::StoreError> {
            Ok(Vec::new())
        }
        fn load_active_runs(&self) -> Result<Vec<PersistedRun>, StoreError> {
            self.inner.load_active_runs()
        }
        fn load_run(&self, id: &str) -> Result<Option<PersistedRun>, StoreError> {
            self.inner.load_run(id)
        }
        fn last_terminal_completed_at(&self, s: &str) -> Result<Option<String>, StoreError> {
            self.inner.last_terminal_completed_at(s)
        }
        fn try_claim_run(
            &self,
            id: &str,
            s: &str,
            p: usize,
            g: usize,
        ) -> Result<Option<ClaimToken>, StoreError> {
            if self.fail_claim.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(StoreError::Backend("injected claim failure".into()));
            }
            self.inner.try_claim_run(id, s, p, g)
        }
        fn renew_claim_for_restore(&self, id: &str, s: &str) -> Result<ClaimToken, StoreError> {
            if self.fail_claim.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(StoreError::Backend("injected renew failure".into()));
            }
            self.inner.renew_claim_for_restore(id, s)
        }
        fn claim_counts(&self, s: &str) -> Result<(usize, usize), StoreError> {
            self.inner.claim_counts(s)
        }
        fn heartbeat_claim(&self, t: &ClaimToken) -> Result<(), StoreError> {
            self.inner.heartbeat_claim(t)
        }
        fn release_claim(&self, t: &ClaimToken) -> Result<(), StoreError> {
            self.inner.release_claim(t)
        }
        fn expired_claims(&self, n: &str) -> Result<Vec<ClaimToken>, StoreError> {
            self.inner.expired_claims(n)
        }
        fn append_event(&self, e: &SopEventRecord) -> Result<u64, StoreError> {
            self.inner.append_event(e)
        }
        fn list_events(&self, id: &str) -> Result<Vec<SopEventRecord>, StoreError> {
            self.inner.list_events(id)
        }
        fn save_proposal(&self, p: &ProposalRecord) -> Result<(), StoreError> {
            self.inner.save_proposal(p)
        }
        fn load_proposal(&self, id: &str) -> Result<Option<ProposalRecord>, StoreError> {
            self.inner.load_proposal(id)
        }
        fn list_proposals(
            &self,
            s: Option<ProposalStatus>,
        ) -> Result<Vec<ProposalRecord>, StoreError> {
            self.inner.list_proposals(s)
        }
        fn prune(&self, p: &RetentionPolicy) -> Result<usize, StoreError> {
            self.inner.prune(p)
        }
        fn health_check(&self) -> bool {
            self.inner.health_check()
        }
        fn backend(&self) -> &'static str {
            "failing-reacquire-test"
        }
    }

    #[test]
    fn resume_fails_closed_when_claim_reacquire_fails() {
        // If the claim store errors during resume, the run must NOT execute
        // uncounted: the resume aborts (Err) and the gate stays WaitingApproval.
        let store = std::sync::Arc::new(FailingReacquireStore {
            inner: InMemoryRunStore::new(),
            fail_claim: std::sync::atomic::AtomicBool::new(false),
        });
        let sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let a = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&a).to_string();
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::WaitingApproval
        );
        // Fail the claim store now (after the admit): the resume reacquire hits a
        // store fault (not capacity backpressure) and must abort fail-closed.
        store
            .fail_claim
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let res = engine.resolve_gate(
            &run_id,
            ApprovalDecision::Approve,
            ApprovalPrincipal::cli(None),
        );
        assert!(
            res.is_err(),
            "resume must abort when the exec claim cannot be re-acquired"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::WaitingApproval,
            "the gate must stay WaitingApproval (re-resolvable), not execute uncounted"
        );
        // A1#2: the claim is secured BEFORE the audit row, so a reacquire failure
        // must leave NO false `gate_resolved` approval row in the ledger (which
        // metrics would otherwise count as a real approval).
        let events = engine.run_events(&run_id).unwrap_or_default();
        assert!(
            !events.iter().any(|ev| ev.kind == "gate_resolved"),
            "a failed resume must not write a gate_resolved row"
        );
    }

    #[test]
    fn checkpoint_approve_reacquire_failure_writes_no_ledger() {
        let store = std::sync::Arc::new(FailingReacquireStore {
            inner: InMemoryRunStore::new(),
            fail_claim: std::sync::atomic::AtomicBool::new(false),
        });
        let mut engine =
            engine_with_sops(vec![capability_checkpoint_sop("cp-claim")]).with_store(store.clone());
        let first = engine.start_run("cp-claim", manual_event()).unwrap();
        let run_id = extract_run_id(&first).to_string();
        let parked = engine
            .drive_headless_deterministic(&run_id, first)
            .expect("drive to checkpoint");
        assert!(matches!(parked, SopRunAction::CheckpointWait { .. }));
        store
            .fail_claim
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let res = engine.resolve_via_broker(
            &run_id,
            ApprovalDecision::Approve,
            ApprovalPrincipal::cli(None),
        );
        assert!(
            res.is_err(),
            "checkpoint approve must abort when the exec claim cannot be re-acquired"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint,
            "the checkpoint must stay parked and re-resolvable"
        );
        let events = engine.run_events(&run_id).unwrap_or_default();
        assert!(
            !events.iter().any(|ev| ev.kind == "gate_resolved"),
            "a failed checkpoint approve must not write a gate_resolved row: {events:?}"
        );
    }

    #[test]
    fn checkpoint_amend_reacquire_failure_writes_no_ledger() {
        let store = std::sync::Arc::new(FailingReacquireStore {
            inner: InMemoryRunStore::new(),
            fail_claim: std::sync::atomic::AtomicBool::new(false),
        });
        let mut engine = engine_with_sops(vec![editable_checkpoint_sop("cp-amend-claim")])
            .with_store(store.clone());
        let first = engine
            .start_run(
                "cp-amend-claim",
                payload_event(r#"{"body":"model draft","repo":"o/r"}"#),
            )
            .unwrap();
        let run_id = extract_run_id(&first).to_string();
        let parked = engine
            .drive_headless_deterministic(&run_id, first)
            .expect("drive to checkpoint");
        assert!(matches!(parked, SopRunAction::CheckpointWait { .. }));
        store
            .fail_claim
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let res = engine.resolve_via_broker(
            &run_id,
            ApprovalDecision::Amend {
                text: "operator edit".into(),
            },
            ApprovalPrincipal::cli(None),
        );
        assert!(
            res.is_err(),
            "checkpoint amend must abort when the exec claim cannot be re-acquired"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint,
            "the checkpoint must stay parked and re-resolvable"
        );
        let events = engine.run_events(&run_id).unwrap_or_default();
        assert!(
            !events.iter().any(|ev| ev.kind == "gate_resolved"),
            "a failed checkpoint amend must not write a gate_resolved row: {events:?}"
        );
    }

    /// Delegates to an in-memory store but can be flipped to fail every
    /// `append_event`, to prove the audit-append failure path rolls back the
    /// reacquired exec claim.
    struct FailingAppendStore {
        inner: InMemoryRunStore,
        fail: std::sync::atomic::AtomicBool,
        fail_save: std::sync::atomic::AtomicBool,
        fail_finish: std::sync::atomic::AtomicBool,
    }
    impl SopRunStore for FailingAppendStore {
        fn save_run(&self, r: &PersistedRun) -> Result<(), StoreError> {
            if self.fail_save.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(StoreError::Backend("injected save_run failure".into()));
            }
            self.inner.save_run(r)
        }
        fn save_run_with_event(
            &self,
            r: &PersistedRun,
            e: &SopEventRecord,
        ) -> Result<u64, StoreError> {
            if self.fail_save.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(StoreError::Backend("injected save_run failure".into()));
            }
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(StoreError::Backend("injected append failure".into()));
            }
            self.inner.save_run_with_event(r, e)
        }
        fn finish_run(&self, id: &str, t: &PersistedRun) -> Result<(), StoreError> {
            if self.fail_finish.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(StoreError::Backend("injected finish failure".into()));
            }
            self.inner.finish_run(id, t)
        }
        fn finish_run_with_event(
            &self,
            id: &str,
            t: &PersistedRun,
            e: &SopEventRecord,
        ) -> Result<u64, StoreError> {
            if self.fail_finish.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(StoreError::Backend("injected finish failure".into()));
            }
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(StoreError::Backend("injected append failure".into()));
            }
            self.inner.finish_run_with_event(id, t, e)
        }
        fn load_terminal_runs(
            &self,
            _limit: usize,
        ) -> Result<Vec<crate::sop::store::PersistedRun>, crate::sop::store::StoreError> {
            Ok(Vec::new())
        }
        fn load_active_runs(&self) -> Result<Vec<PersistedRun>, StoreError> {
            self.inner.load_active_runs()
        }
        fn load_run(&self, id: &str) -> Result<Option<PersistedRun>, StoreError> {
            self.inner.load_run(id)
        }
        fn last_terminal_completed_at(&self, s: &str) -> Result<Option<String>, StoreError> {
            self.inner.last_terminal_completed_at(s)
        }
        fn try_claim_run(
            &self,
            id: &str,
            s: &str,
            p: usize,
            g: usize,
        ) -> Result<Option<ClaimToken>, StoreError> {
            self.inner.try_claim_run(id, s, p, g)
        }
        fn renew_claim_for_restore(&self, id: &str, s: &str) -> Result<ClaimToken, StoreError> {
            self.inner.renew_claim_for_restore(id, s)
        }
        fn claim_counts(&self, s: &str) -> Result<(usize, usize), StoreError> {
            self.inner.claim_counts(s)
        }
        fn heartbeat_claim(&self, t: &ClaimToken) -> Result<(), StoreError> {
            self.inner.heartbeat_claim(t)
        }
        fn release_claim(&self, t: &ClaimToken) -> Result<(), StoreError> {
            self.inner.release_claim(t)
        }
        fn expired_claims(&self, n: &str) -> Result<Vec<ClaimToken>, StoreError> {
            self.inner.expired_claims(n)
        }
        fn append_event(&self, e: &SopEventRecord) -> Result<u64, StoreError> {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(StoreError::Backend("injected append failure".into()));
            }
            self.inner.append_event(e)
        }
        fn list_events(&self, id: &str) -> Result<Vec<SopEventRecord>, StoreError> {
            self.inner.list_events(id)
        }
        fn save_proposal(&self, p: &ProposalRecord) -> Result<(), StoreError> {
            self.inner.save_proposal(p)
        }
        fn load_proposal(&self, id: &str) -> Result<Option<ProposalRecord>, StoreError> {
            self.inner.load_proposal(id)
        }
        fn list_proposals(
            &self,
            s: Option<ProposalStatus>,
        ) -> Result<Vec<ProposalRecord>, StoreError> {
            self.inner.list_proposals(s)
        }
        fn prune(&self, p: &RetentionPolicy) -> Result<usize, StoreError> {
            self.inner.prune(p)
        }
        fn health_check(&self) -> bool {
            self.inner.health_check()
        }
        fn backend(&self) -> &'static str {
            "failing-append-test"
        }
    }

    #[test]
    fn audit_append_failure_rolls_back_reacquired_claim() {
        // A gate approval reacquires the exec claim BEFORE the audit append. If that
        // append then fails, the run stays WaitingApproval - so the reacquired claim
        // MUST be rolled back, else the parked run keeps occupying an exec slot and
        // wrongly defers later triggers.
        let store = std::sync::Arc::new(FailingAppendStore {
            inner: InMemoryRunStore::new(),
            fail: std::sync::atomic::AtomicBool::new(false),
            fail_save: std::sync::atomic::AtomicBool::new(false),
            fail_finish: std::sync::atomic::AtomicBool::new(false),
        });
        let sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let a = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&a).to_string();
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (0, 0),
            "a parked run holds no exec claim"
        );
        // Now make the audit append fail, then approve.
        store.fail.store(true, std::sync::atomic::Ordering::SeqCst);
        let res = engine.resolve_gate(
            &run_id,
            ApprovalDecision::Approve,
            ApprovalPrincipal::cli(None),
        );
        assert!(
            res.is_err(),
            "resolution aborts when the audit row cannot be written"
        );
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (0, 0),
            "the reacquired claim is rolled back on audit-append failure"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::WaitingApproval,
            "the gate stays waiting (re-resolvable)"
        );
    }

    #[test]
    fn approval_active_persist_failure_rolls_back_transition_and_ledger() {
        let store = std::sync::Arc::new(FailingAppendStore {
            inner: InMemoryRunStore::new(),
            fail: std::sync::atomic::AtomicBool::new(false),
            fail_save: std::sync::atomic::AtomicBool::new(false),
            fail_finish: std::sync::atomic::AtomicBool::new(false),
        });
        let sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (0, 0),
            "the gate must be durably parked before this test flips save_run failures on"
        );

        store
            .fail_save
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let err = engine
            .resolve_gate(
                &run_id,
                ApprovalDecision::Approve,
                ApprovalPrincipal::cli(Some("ZeroClawOperator".into())),
            )
            .expect_err("active transition persistence failure must reject approval");
        assert!(err.to_string().contains("injected save_run failure"));
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::WaitingApproval,
            "failed active persistence must roll the in-memory gate back to waiting"
        );
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (0, 0),
            "the claim reacquired for the rejected approval must be released"
        );
        let events = engine.run_events(&run_id).unwrap_or_default();
        assert!(
            !events.iter().any(|ev| ev.kind == "gate_resolved"),
            "a failed active transition must not append a gate_resolved row: {events:?}"
        );
    }

    #[test]
    fn approval_schema_reject_failure_rolls_back_without_partial_terminal_state() {
        let store = std::sync::Arc::new(FailingAppendStore {
            inner: InMemoryRunStore::new(),
            fail: std::sync::atomic::AtomicBool::new(false),
            fail_save: std::sync::atomic::AtomicBool::new(false),
            fail_finish: std::sync::atomic::AtomicBool::new(false),
        });
        let sop = test_sop(
            "schema-gate",
            SopExecutionMode::Supervised,
            SopPriority::Normal,
        );
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let event = SopEvent {
            source: SopTriggerSource::Manual,
            topic: None,
            payload: Some("{}".into()),
            timestamp: now_iso8601(),
        };
        let action = engine.start_run("schema-gate", event).unwrap();
        let run_id = extract_run_id(&action).to_string();
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::WaitingApproval
        );
        let mut tightened = test_sop(
            "schema-gate",
            SopExecutionMode::Supervised,
            SopPriority::Normal,
        );
        tightened.steps[0].schema = Some(StepSchema {
            input: Some(required_object_schema("ok")),
            output: None,
        });
        engine.set_sops_for_test(vec![tightened]);

        store
            .fail_finish
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let err = engine
            .resolve_gate(
                &run_id,
                ApprovalDecision::Approve,
                ApprovalPrincipal::cli(Some("ZeroClawOperator".into())),
            )
            .expect_err("terminal schema-reject commit failure must reject approval");
        assert!(err.to_string().contains("injected finish failure"));
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::WaitingApproval,
            "failed terminal persistence must restore the in-memory gate"
        );
        assert!(
            engine.finished_runs(None).is_empty(),
            "failed approval must not push a terminal run into the cache"
        );
        assert_eq!(
            store.load_run(&run_id).unwrap().unwrap().run.status,
            SopRunStatus::WaitingApproval,
            "durable state must remain the parked gate"
        );
        assert_eq!(
            store.claim_counts("schema-gate").unwrap(),
            (0, 0),
            "the reacquired claim must be released after the rejected approval"
        );
        let events = store.list_events(&run_id).unwrap();
        assert!(
            !events.iter().any(|ev| ev.kind == "gate_resolved"),
            "the rejected approval must not append gate_resolved: {events:?}"
        );
        assert!(
            !events.iter().any(|ev| ev.kind == "step_schema_reject"),
            "secondary schema events must wait for the terminal gate commit: {events:?}"
        );
    }

    #[test]
    fn approval_route_pending_failure_rolls_back_without_step_skipped_event() {
        let store = std::sync::Arc::new(FailingAppendStore {
            inner: InMemoryRunStore::new(),
            fail: std::sync::atomic::AtomicBool::new(false),
            fail_save: std::sync::atomic::AtomicBool::new(false),
            fail_finish: std::sync::atomic::AtomicBool::new(false),
        });
        let sop = test_sop(
            "route-gate",
            SopExecutionMode::Supervised,
            SopPriority::Normal,
        );
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let action = engine.start_run("route-gate", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let mut changed = test_sop(
            "route-gate",
            SopExecutionMode::Supervised,
            SopPriority::Normal,
        );
        changed.steps[0].routing.depends_on = vec![42];
        engine.set_sops_for_test(vec![changed]);
        store
            .fail_save
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let err = engine
            .resolve_gate(
                &run_id,
                ApprovalDecision::Approve,
                ApprovalPrincipal::cli(Some("ZeroClawOperator".into())),
            )
            .expect_err("route-ineligible active commit failure must reject approval");
        assert!(err.to_string().contains("injected save_run failure"));
        let run = engine.get_run(&run_id).unwrap();
        assert_eq!(
            run.status,
            SopRunStatus::WaitingApproval,
            "failed pending persistence must restore the in-memory gate"
        );
        assert!(
            run.step_results.is_empty(),
            "pending skipped step must roll back with the gate"
        );
        assert_eq!(
            store.load_run(&run_id).unwrap().unwrap().run.status,
            SopRunStatus::WaitingApproval,
            "durable state must remain the parked gate"
        );
        assert_eq!(
            store.claim_counts("route-gate").unwrap(),
            (0, 0),
            "the reacquired claim must be released after the rejected approval"
        );
        assert!(
            engine.finished_runs(None).is_empty(),
            "route-ineligible active failure must not create terminal cache entries"
        );
        let events = store.list_events(&run_id).unwrap();
        assert!(
            !events.iter().any(|ev| ev.kind == "gate_resolved"),
            "the rejected approval must not append gate_resolved: {events:?}"
        );
        assert!(
            !events.iter().any(|ev| ev.kind == "step_skipped"),
            "secondary pending events must wait for the active gate commit: {events:?}"
        );
    }

    /// Delegates to an in-memory store but fails every `save_run`, to prove a park
    /// does NOT release its exec claim when the parked snapshot cannot be durably
    /// persisted.
    struct FailingSaveStore {
        inner: InMemoryRunStore,
    }
    impl SopRunStore for FailingSaveStore {
        fn save_run(&self, _r: &PersistedRun) -> Result<(), StoreError> {
            Err(StoreError::Backend("injected save_run failure".into()))
        }
        fn save_run_with_event(
            &self,
            _r: &PersistedRun,
            _e: &SopEventRecord,
        ) -> Result<u64, StoreError> {
            Err(StoreError::Backend("injected save_run failure".into()))
        }
        fn finish_run(&self, id: &str, t: &PersistedRun) -> Result<(), StoreError> {
            self.inner.finish_run(id, t)
        }
        fn finish_run_with_event(
            &self,
            id: &str,
            t: &PersistedRun,
            e: &SopEventRecord,
        ) -> Result<u64, StoreError> {
            self.inner.finish_run_with_event(id, t, e)
        }
        fn load_terminal_runs(
            &self,
            _limit: usize,
        ) -> Result<Vec<crate::sop::store::PersistedRun>, crate::sop::store::StoreError> {
            Ok(Vec::new())
        }
        fn load_active_runs(&self) -> Result<Vec<PersistedRun>, StoreError> {
            self.inner.load_active_runs()
        }
        fn load_run(&self, id: &str) -> Result<Option<PersistedRun>, StoreError> {
            self.inner.load_run(id)
        }
        fn last_terminal_completed_at(&self, s: &str) -> Result<Option<String>, StoreError> {
            self.inner.last_terminal_completed_at(s)
        }
        fn try_claim_run(
            &self,
            id: &str,
            s: &str,
            p: usize,
            g: usize,
        ) -> Result<Option<ClaimToken>, StoreError> {
            self.inner.try_claim_run(id, s, p, g)
        }
        fn renew_claim_for_restore(&self, id: &str, s: &str) -> Result<ClaimToken, StoreError> {
            self.inner.renew_claim_for_restore(id, s)
        }
        fn claim_counts(&self, s: &str) -> Result<(usize, usize), StoreError> {
            self.inner.claim_counts(s)
        }
        fn heartbeat_claim(&self, t: &ClaimToken) -> Result<(), StoreError> {
            self.inner.heartbeat_claim(t)
        }
        fn release_claim(&self, t: &ClaimToken) -> Result<(), StoreError> {
            self.inner.release_claim(t)
        }
        fn expired_claims(&self, n: &str) -> Result<Vec<ClaimToken>, StoreError> {
            self.inner.expired_claims(n)
        }
        fn append_event(&self, e: &SopEventRecord) -> Result<u64, StoreError> {
            self.inner.append_event(e)
        }
        fn list_events(&self, id: &str) -> Result<Vec<SopEventRecord>, StoreError> {
            self.inner.list_events(id)
        }
        fn save_proposal(&self, p: &ProposalRecord) -> Result<(), StoreError> {
            self.inner.save_proposal(p)
        }
        fn load_proposal(&self, id: &str) -> Result<Option<ProposalRecord>, StoreError> {
            self.inner.load_proposal(id)
        }
        fn list_proposals(
            &self,
            s: Option<ProposalStatus>,
        ) -> Result<Vec<ProposalRecord>, StoreError> {
            self.inner.list_proposals(s)
        }
        fn prune(&self, p: &RetentionPolicy) -> Result<usize, StoreError> {
            self.inner.prune(p)
        }
        fn health_check(&self) -> bool {
            self.inner.health_check()
        }
        fn backend(&self) -> &'static str {
            "failing-save-test"
        }
    }

    #[test]
    fn parked_approval_keeps_its_claim_when_the_snapshot_persist_fails() {
        // Regression: parking frees the exec slot ONLY after the parked snapshot is
        // durably persisted. If save_run fails, the claim is KEPT (fail closed) so
        // the parked run is never both claimless AND un-persisted - a crash would
        // otherwise lose the approval while newer triggers had already admitted
        // into the "freed" slot.
        let store = std::sync::Arc::new(FailingSaveStore {
            inner: InMemoryRunStore::new(),
        });
        let sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let a = engine.start_run("s1", manual_event()).unwrap();
        assert!(
            matches!(
                a,
                SopRunAction::Pending {
                    step: 1,
                    ref reason,
                    ..
                } if reason.contains("park snapshot not yet durably persisted")
            ),
            "a supervised first step reports durable pending while keeping its claim, got {a:?}"
        );
        let run_id = extract_run_id(&a).to_string();
        assert!(
            engine.is_park_persist_pending(&run_id),
            "the failed park persist must be tracked until a later retry succeeds"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::WaitingApproval,
            "the canonical run must stay parked while the transient action reports Pending"
        );
        let advance = engine.advance_step(
            &run_id,
            SopStepResult {
                step_number: 1,
                status: SopStepStatus::Completed,
                output: "should not advance".into(),
                started_at: now_iso8601(),
                completed_at: Some(now_iso8601()),
                effective_agent: None,
                tool_calls: Vec::new(),
            },
        );
        assert!(
            advance.is_err(),
            "sop_advance must not bypass an approval gate whose park snapshot is still pending"
        );
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (1, 1),
            "the exec claim is KEPT when the parked snapshot cannot be persisted"
        );
        assert!(
            !engine.can_start("s1"),
            "the held slot must not admit a new trigger while the park is un-persisted"
        );
    }

    #[test]
    fn checkpoint_park_keeps_its_claim_when_the_snapshot_persist_fails() {
        // Same fail-closed guarantee as the approval-park case, for the
        // deterministic-checkpoint park site.
        let store = std::sync::Arc::new(FailingSaveStore {
            inner: InMemoryRunStore::new(),
        });
        let mut engine =
            engine_with_sops(vec![deterministic_sop("det-cp")]).with_store(store.clone());
        let action = engine.start_run("det-cp", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let action = engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1-out"), None)
            .unwrap();
        assert!(
            matches!(
                action,
                SopRunAction::Pending {
                    step: 2,
                    ref reason,
                    ..
                } if reason.contains("park snapshot not yet durably persisted")
            ),
            "a checkpoint park reports durable pending while keeping its claim, got {action:?}"
        );
        assert!(
            engine.is_park_persist_pending(&run_id),
            "the failed checkpoint persist must be tracked until a later retry succeeds"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint,
            "the canonical run must stay parked while the transient action reports Pending"
        );
        let advance = engine.advance_step(
            &run_id,
            SopStepResult {
                step_number: 2,
                status: SopStepStatus::Completed,
                output: "should not advance".into(),
                started_at: now_iso8601(),
                completed_at: Some(now_iso8601()),
                effective_agent: None,
                tool_calls: Vec::new(),
            },
        );
        assert!(
            advance.is_err(),
            "sop_advance must not bypass a checkpoint whose park snapshot is still pending"
        );
        assert_eq!(
            store.claim_counts("det-cp").unwrap(),
            (1, 1),
            "the exec claim is KEPT when the checkpoint snapshot cannot be persisted"
        );
        assert!(
            !engine.can_start("det-cp"),
            "the held slot must not admit a new trigger while the checkpoint is un-persisted"
        );
    }

    #[test]
    fn resolve_gate_refuses_to_approve_while_park_persist_is_pending() {
        // A failed park persist keeps the exec claim and downgrades the exposed
        // action to Pending, because there is no durably parked approval row to
        // resolve yet. Any manual approval attempt must fail without releasing
        // the pre-existing kept claim.
        let store = std::sync::Arc::new(FailingSaveStore {
            inner: InMemoryRunStore::new(),
        });
        let sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let a = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&a).to_string();
        assert!(
            engine.is_park_persist_pending(&run_id),
            "the failed park persist must be tracked while the claim is kept"
        );
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (1, 1),
            "the exec claim is KEPT when the parked snapshot cannot be persisted"
        );

        let res = engine.resolve_gate(
            &run_id,
            ApprovalDecision::Approve,
            ApprovalPrincipal::cli(Some("ZeroClawOperator".into())),
        );
        assert!(
            res.is_err(),
            "approval must not resume while the park's snapshot is not yet durably persisted"
        );
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (1, 1),
            "the pre-existing kept claim must survive the refused approval attempt"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::WaitingApproval,
            "the run stays parked, re-resolvable once the park persists"
        );
    }

    #[test]
    fn approve_step_refuses_to_resume_while_checkpoint_persist_is_pending() {
        // Same class of regression as the approval park case, for the
        // deterministic-checkpoint resume path.
        let store = std::sync::Arc::new(FailingSaveStore {
            inner: InMemoryRunStore::new(),
        });
        let mut engine =
            engine_with_sops(vec![deterministic_sop("det-cp")]).with_store(store.clone());
        let action = engine.start_run("det-cp", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let action = engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1-out"), None)
            .unwrap();
        assert!(
            matches!(
                action,
                SopRunAction::Pending {
                    step: 2,
                    ref reason,
                    ..
                } if reason.contains("park snapshot not yet durably persisted")
            ),
            "the failed checkpoint persist must surface as durable pending, got {action:?}"
        );
        assert!(
            engine.is_park_persist_pending(&run_id),
            "the failed checkpoint persist must be tracked while the claim is kept"
        );
        assert_eq!(
            store.claim_counts("det-cp").unwrap(),
            (1, 1),
            "the exec claim is KEPT when the checkpoint snapshot cannot be persisted"
        );

        let res = engine.approve_step(&run_id);
        assert!(
            res.is_err(),
            "resume must be refused while the checkpoint's snapshot is not yet durably persisted"
        );
        assert_eq!(
            store.claim_counts("det-cp").unwrap(),
            (1, 1),
            "the pre-existing kept claim must survive the refused resume attempt"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint,
            "the run stays parked, re-resolvable once the checkpoint persists"
        );
    }

    #[test]
    fn resume_deterministic_run_refuses_to_resume_while_checkpoint_persist_is_pending() {
        // Same class of regression, via the restore-path entry point.
        let store = std::sync::Arc::new(FailingSaveStore {
            inner: InMemoryRunStore::new(),
        });
        let mut engine =
            engine_with_sops(vec![deterministic_sop("det-cp")]).with_store(store.clone());
        let action = engine.start_run("det-cp", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let action = engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1-out"), None)
            .unwrap();
        assert!(
            matches!(
                action,
                SopRunAction::Pending {
                    step: 2,
                    ref reason,
                    ..
                } if reason.contains("park snapshot not yet durably persisted")
            ),
            "the failed checkpoint persist must surface as durable pending, got {action:?}"
        );
        assert!(
            engine.is_park_persist_pending(&run_id),
            "the failed checkpoint persist must be tracked while the claim is kept"
        );
        assert_eq!(
            store.claim_counts("det-cp").unwrap(),
            (1, 1),
            "the exec claim is KEPT when the checkpoint snapshot cannot be persisted"
        );

        let mut step_outputs = HashMap::new();
        step_outputs.insert(1u32, serde_json::json!("s1-out"));
        let state = DeterministicRunState {
            run_id: run_id.clone(),
            sop_name: "det-cp".to_string(),
            last_completed_step: 1,
            total_steps: 3,
            step_outputs,
            persisted_at: now_iso8601(),
            llm_calls_saved: 0,
            paused_at_checkpoint: true,
        };

        let res = engine.resume_deterministic_run(state);
        assert!(
            res.is_err(),
            "resume must be refused while the checkpoint's snapshot is not yet durably persisted"
        );
        assert_eq!(
            store.claim_counts("det-cp").unwrap(),
            (1, 1),
            "the pre-existing kept claim must survive the refused resume attempt"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint,
            "the run stays parked, re-resolvable once the checkpoint persists"
        );
    }

    /// A test store with REAL, test-controllable claim-lease semantics - unlike
    /// `InMemoryRunStore`, whose claims carry a permanently empty (never-expiring)
    /// lease. Can inject either `save_run` or terminal `finish_run` failures while
    /// keeping real expiring claims, so maintenance tests can prove retained
    /// claims are renewed rather than reaped.
    struct FailingSaveLeasedStore {
        before_park: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
        inner: InMemoryRunStore,
        claims: std::sync::Mutex<std::collections::HashMap<String, ClaimToken>>,
        fail_save: std::sync::atomic::AtomicBool,
        fail_next_save: std::sync::atomic::AtomicBool,
        fail_finish: std::sync::atomic::AtomicBool,
        fail_marker: std::sync::atomic::AtomicBool,
        fail_release: std::sync::atomic::AtomicBool,
        fail_has_retained: std::sync::atomic::AtomicBool,
    }
    impl FailingSaveLeasedStore {
        fn healthy() -> Self {
            Self {
                before_park: Default::default(),
                inner: InMemoryRunStore::new(),
                claims: std::sync::Mutex::new(std::collections::HashMap::new()),
                fail_save: std::sync::atomic::AtomicBool::new(false),
                fail_next_save: std::sync::atomic::AtomicBool::new(false),
                fail_finish: std::sync::atomic::AtomicBool::new(false),
                fail_marker: std::sync::atomic::AtomicBool::new(false),
                fail_release: std::sync::atomic::AtomicBool::new(false),
                fail_has_retained: std::sync::atomic::AtomicBool::new(false),
            }
        }
        fn new() -> Self {
            Self {
                before_park: Default::default(),
                inner: InMemoryRunStore::new(),
                claims: std::sync::Mutex::new(std::collections::HashMap::new()),
                fail_save: std::sync::atomic::AtomicBool::new(true),
                fail_next_save: std::sync::atomic::AtomicBool::new(false),
                fail_finish: std::sync::atomic::AtomicBool::new(false),
                fail_marker: std::sync::atomic::AtomicBool::new(false),
                fail_release: std::sync::atomic::AtomicBool::new(false),
                fail_has_retained: std::sync::atomic::AtomicBool::new(false),
            }
        }
        fn finish_fails() -> Self {
            Self {
                before_park: Default::default(),
                inner: InMemoryRunStore::new(),
                claims: std::sync::Mutex::new(std::collections::HashMap::new()),
                fail_save: std::sync::atomic::AtomicBool::new(false),
                fail_next_save: std::sync::atomic::AtomicBool::new(false),
                fail_finish: std::sync::atomic::AtomicBool::new(true),
                fail_marker: std::sync::atomic::AtomicBool::new(false),
                fail_release: std::sync::atomic::AtomicBool::new(false),
                fail_has_retained: std::sync::atomic::AtomicBool::new(false),
            }
        }
        fn finish_and_marker_fail() -> Self {
            Self {
                before_park: Default::default(),
                inner: InMemoryRunStore::new(),
                claims: std::sync::Mutex::new(std::collections::HashMap::new()),
                fail_save: std::sync::atomic::AtomicBool::new(false),
                fail_next_save: std::sync::atomic::AtomicBool::new(false),
                fail_finish: std::sync::atomic::AtomicBool::new(true),
                fail_marker: std::sync::atomic::AtomicBool::new(true),
                fail_release: std::sync::atomic::AtomicBool::new(false),
                fail_has_retained: std::sync::atomic::AtomicBool::new(false),
            }
        }
        fn fail_next_save(&self) {
            self.fail_next_save
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        /// Inject a claim-release failure: the next (and subsequent) `release_claim`
        /// calls error AND leave the claim row in place, modelling a transient store
        /// fault during the checkpoint-denial continuation release.
        fn set_fail_release(&self, on: bool) {
            self.fail_release
                .store(on, std::sync::atomic::Ordering::SeqCst);
        }
        /// Inject a retention-marker inspection failure: `has_retained_terminal_rollback_claim`
        /// errors, modelling a transient claim-store read fault during restore.
        fn set_fail_has_retained(&self, on: bool) {
            self.fail_has_retained
                .store(on, std::sync::atomic::Ordering::SeqCst);
        }
        fn should_fail_save(&self) -> bool {
            self.fail_save.load(std::sync::atomic::Ordering::SeqCst)
                || self
                    .fail_next_save
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
        }
        /// Force an existing claim's lease into the past, simulating a claim that
        /// was taken but never subsequently renewed.
        fn expire_claim_now(&self, run_id: &str) {
            if let Some(token) = self.claims.lock().unwrap().get_mut(run_id) {
                token.lease_expires = "2000-01-01T00:00:00Z".to_string();
            }
        }
    }
    impl SopRunStore for FailingSaveLeasedStore {
        fn save_run(&self, r: &PersistedRun) -> Result<(), StoreError> {
            if self.should_fail_save() {
                Err(StoreError::Backend("injected save_run failure".into()))
            } else {
                self.inner.save_run(r)
            }
        }
        fn save_run_with_event(
            &self,
            r: &PersistedRun,
            e: &SopEventRecord,
        ) -> Result<u64, StoreError> {
            // Force a competing write between the driver's check and park CAS.
            if e.kind == "run_paused_by_operator"
                && let Some(hook) = self.before_park.lock().take()
            {
                hook();
            }
            if self.should_fail_save() {
                Err(StoreError::Backend("injected save_run failure".into()))
            } else {
                self.inner.save_run_with_event(r, e)
            }
        }
        fn finish_run(&self, id: &str, t: &PersistedRun) -> Result<(), StoreError> {
            if self.fail_finish.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(StoreError::Backend("injected finish failure".into()));
            }
            self.inner.finish_run(id, t)?;
            self.claims.lock().unwrap().remove(id);
            Ok(())
        }
        fn finish_run_with_event(
            &self,
            id: &str,
            t: &PersistedRun,
            e: &SopEventRecord,
        ) -> Result<u64, StoreError> {
            if self.fail_finish.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(StoreError::Backend("injected finish failure".into()));
            }
            let seq = self.inner.finish_run_with_event(id, t, e)?;
            self.claims.lock().unwrap().remove(id);
            Ok(seq)
        }
        fn load_terminal_runs(
            &self,
            _limit: usize,
        ) -> Result<Vec<crate::sop::store::PersistedRun>, crate::sop::store::StoreError> {
            Ok(Vec::new())
        }
        fn load_active_runs(&self) -> Result<Vec<PersistedRun>, StoreError> {
            self.inner.load_active_runs()
        }
        fn load_run(&self, id: &str) -> Result<Option<PersistedRun>, StoreError> {
            self.inner.load_run(id)
        }
        fn last_terminal_completed_at(&self, s: &str) -> Result<Option<String>, StoreError> {
            self.inner.last_terminal_completed_at(s)
        }
        fn try_claim_run(
            &self,
            run_id: &str,
            sop_name: &str,
            per_sop_cap: usize,
            global_cap: usize,
        ) -> Result<Option<ClaimToken>, StoreError> {
            let mut claims = self.claims.lock().unwrap();
            if claims.contains_key(run_id) {
                return Ok(None);
            }
            let active_for_sop = claims.values().filter(|c| c.sop_name == sop_name).count();
            if active_for_sop >= per_sop_cap || claims.len() >= global_cap {
                return Ok(None);
            }
            let now = now_iso8601();
            let token = ClaimToken {
                run_id: run_id.to_string(),
                sop_name: sop_name.to_string(),
                claimed_at: now,
                // Far-future: this test drives expiry explicitly via
                // `expire_claim_now`/`heartbeat_claim`, not real elapsed time.
                lease_expires: "2099-01-01T00:00:00Z".to_string(),
                holder: "leased-test".to_string(),
            };
            claims.insert(run_id.to_string(), token.clone());
            Ok(Some(token))
        }
        fn try_claim_abandoned_pause(
            &self,
            id: &str,
            sop: &str,
            revision: u64,
        ) -> Result<bool, StoreError> {
            if self.load_run(id)?.is_some_and(|r| r.revision == revision)
                && self
                    .expired_claims(&now_iso8601())?
                    .iter()
                    .any(|t| t.run_id == id)
            {
                self.renew_claim_for_restore(id, sop)?;
                return Ok(true);
            }
            Ok(false)
        }
        fn renew_claim_for_restore(
            &self,
            run_id: &str,
            sop_name: &str,
        ) -> Result<ClaimToken, StoreError> {
            let token = ClaimToken {
                run_id: run_id.to_string(),
                sop_name: sop_name.to_string(),
                claimed_at: now_iso8601(),
                lease_expires: "2099-01-01T00:00:00Z".to_string(),
                holder: "leased-test".to_string(),
            };
            self.claims
                .lock()
                .unwrap()
                .insert(run_id.to_string(), token.clone());
            Ok(token)
        }
        fn mark_claim_retained_after_terminal_rollback(
            &self,
            run_id: &str,
        ) -> Result<(), StoreError> {
            if self.fail_marker.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(StoreError::Backend("injected marker failure".into()));
            }
            if let Some(token) = self.claims.lock().unwrap().get_mut(run_id) {
                token.holder = crate::sop::store::RETAINED_TERMINAL_ROLLBACK_HOLDER.to_string();
            }
            Ok(())
        }
        fn has_retained_terminal_rollback_claim(&self, run_id: &str) -> Result<bool, StoreError> {
            if self
                .fail_has_retained
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(StoreError::Backend(
                    "injected retention-marker inspection failure".into(),
                ));
            }
            Ok(self
                .claims
                .lock()
                .unwrap()
                .get(run_id)
                .is_some_and(|token| {
                    token.holder == crate::sop::store::RETAINED_TERMINAL_ROLLBACK_HOLDER
                }))
        }
        fn claim_counts(&self, sop_name: &str) -> Result<(usize, usize), StoreError> {
            let claims = self.claims.lock().unwrap();
            let per_sop = claims.values().filter(|c| c.sop_name == sop_name).count();
            Ok((per_sop, claims.len()))
        }
        fn heartbeat_claim(&self, token: &ClaimToken) -> Result<(), StoreError> {
            if let Some(existing) = self.claims.lock().unwrap().get_mut(&token.run_id) {
                existing.lease_expires = "2099-01-01T00:00:00Z".to_string();
            }
            Ok(())
        }
        fn release_claim(&self, token: &ClaimToken) -> Result<(), StoreError> {
            if self.fail_release.load(std::sync::atomic::Ordering::SeqCst) {
                // Model a transient store fault: the claim row survives the failed
                // release so a swallowed failure would leak it.
                return Err(StoreError::Backend("injected release failure".into()));
            }
            self.claims.lock().unwrap().remove(&token.run_id);
            Ok(())
        }
        fn expired_claims(&self, now_iso: &str) -> Result<Vec<ClaimToken>, StoreError> {
            let claims = self.claims.lock().unwrap();
            Ok(claims
                .values()
                .filter(|c| c.lease_expires.as_str() <= now_iso)
                .cloned()
                .collect())
        }
        fn append_event(&self, e: &SopEventRecord) -> Result<u64, StoreError> {
            self.inner.append_event(e)
        }
        fn list_events(&self, id: &str) -> Result<Vec<SopEventRecord>, StoreError> {
            self.inner.list_events(id)
        }
        fn save_proposal(&self, p: &ProposalRecord) -> Result<(), StoreError> {
            self.inner.save_proposal(p)
        }
        fn load_proposal(&self, id: &str) -> Result<Option<ProposalRecord>, StoreError> {
            self.inner.load_proposal(id)
        }
        fn list_proposals(
            &self,
            s: Option<ProposalStatus>,
        ) -> Result<Vec<ProposalRecord>, StoreError> {
            self.inner.list_proposals(s)
        }
        fn prune(&self, p: &RetentionPolicy) -> Result<usize, StoreError> {
            self.inner.prune(p)
        }
        fn health_check(&self) -> bool {
            self.inner.health_check()
        }
        fn backend(&self) -> &'static str {
            "failing-save-leased-test"
        }
    }

    #[test]
    fn parked_claim_kept_after_failed_persist_survives_maintenance_reap() {
        // Keeping the claim on a failed park
        // persist is only fail-closed if the kept claim's lease keeps being
        // renewed. Without tracking it in `claims_pending_persist`,
        // `heartbeat_active_claims` skips it (parked status), its lease goes
        // un-renewed, and `reap_expired_claims` reclaims it once the lease is in
        // the past - silently undoing the fail-closed keep and letting a newer
        // trigger over-admit.
        let store = std::sync::Arc::new(FailingSaveLeasedStore::new());
        let sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let a = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&a).to_string();
        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (1, 1),
            "the exec claim is KEPT when the parked snapshot cannot be persisted"
        );

        // Simulate real time passing with no heartbeat since the original claim:
        // force the lease into the past, as if an hour had gone by unrenewed.
        store.expire_claim_now(&run_id);

        // A maintenance tick must renew the kept claim's lease (via
        // `retry_pending_park_persists` + `heartbeat_active_claims`) before the
        // reaper runs, so the now-expired-in-the-past lease gets refreshed rather
        // than reclaimed.
        engine.run_maintenance_tick();

        assert_eq!(
            store.claim_counts("s1").unwrap(),
            (1, 1),
            "the kept claim must survive the maintenance tick's reaper - it must be \
             heartbeated, not silently reclaimed once its (unrenewed) lease is in the past"
        );
        assert!(
            !engine.can_start("s1"),
            "the slot must still be held after the tick - the park is still un-persisted"
        );
    }

    #[test]
    fn checkpoint_state_file_failure_keeps_run_executing_and_claim_renewed() {
        let store = std::sync::Arc::new(FailingSaveLeasedStore::healthy());
        let mut sop = deterministic_sop("det-cp-state-file-fails");
        let location_file = std::env::temp_dir().join(format!(
            "zc-state-location-file-{}",
            now_iso8601().replace(':', "-")
        ));
        std::fs::write(&location_file, "not a directory").unwrap();
        sop.location = Some(location_file.clone());

        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let action = engine
            .start_run("det-cp-state-file-fails", manual_event())
            .unwrap();
        let run_id = extract_run_id(&action).to_string();

        engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1-out"), None)
            .expect_err("checkpoint state-file write must fail for a file-valued location");
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::Running,
            "state-file failure must not park the run before the checkpoint is durable"
        );
        assert!(
            !engine.is_park_persist_pending(&run_id),
            "state-file failure happens before park-persist retry tracking is needed"
        );
        assert_eq!(
            store.claim_counts("det-cp-state-file-fails").unwrap(),
            (1, 1),
            "the still-running run keeps its execution claim"
        );

        store.expire_claim_now(&run_id);
        let summary = engine.run_maintenance_tick();
        assert_eq!(
            summary.reaped_claims, 0,
            "maintenance must heartbeat the still-running claim before reaping"
        );
        assert_eq!(
            store.claim_counts("det-cp-state-file-fails").unwrap(),
            (1, 1),
            "the execution claim remains live after maintenance"
        );

        let _ = std::fs::remove_file(location_file);
    }

    #[test]
    fn denied_checkpoint_terminal_rollback_claim_survives_restart_and_maintenance_reap() {
        let store = std::sync::Arc::new(FailingSaveLeasedStore::finish_fails());
        let mut sop = deterministic_sop("det-cp-deny-finish-lease");
        sop.max_concurrent = 1;
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let action = engine
            .start_run("det-cp-deny-finish-lease", manual_event())
            .unwrap();
        let run_id = extract_run_id(&action).to_string();

        let checkpoint = engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1-out"), None)
            .unwrap();
        assert!(matches!(checkpoint, SopRunAction::CheckpointWait { .. }));
        assert_eq!(
            store.claim_counts("det-cp-deny-finish-lease").unwrap(),
            (0, 0),
            "a durably parked checkpoint starts without an execution claim"
        );

        let err = engine
            .decide_checkpoint(&run_id, ApprovalDecision::Deny { reason: None })
            .expect_err("terminal persistence failure must reject the denial");
        assert!(err.to_string().contains("injected finish failure"));
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint
        );
        assert_eq!(
            store.claim_counts("det-cp-deny-finish-lease").unwrap(),
            (1, 1),
            "the failed terminal write keeps the reacquired claim fail-closed"
        );

        let mut restored_sop = deterministic_sop("det-cp-deny-finish-lease");
        restored_sop.max_concurrent = 1;
        let mut restored = engine_with_sops(vec![restored_sop]).with_store(store.clone());
        restored.restore_runs();
        assert_eq!(
            restored.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint,
            "restart must restore the parked checkpoint run"
        );
        assert_eq!(
            store.claim_counts("det-cp-deny-finish-lease").unwrap(),
            (1, 1),
            "restore must preserve the retained terminal-rollback claim"
        );
        assert!(
            !restored.can_start("det-cp-deny-finish-lease"),
            "the retained claim must still block duplicate admission after restart"
        );

        store.expire_claim_now(&run_id);
        let summary = restored.run_maintenance_tick();

        assert_eq!(
            summary.reaped_claims, 0,
            "maintenance must heartbeat the retained terminal-rollback claim before reaping"
        );
        assert_eq!(
            store.claim_counts("det-cp-deny-finish-lease").unwrap(),
            (1, 1),
            "the retained checkpoint-denial claim must survive an expired-lease sweep"
        );
        assert!(
            !restored.can_start("det-cp-deny-finish-lease"),
            "the retained claim must keep the execution slot held until the denial is retried"
        );
    }

    #[test]
    fn denied_checkpoint_marker_failure_aborts_without_retained_claim() {
        let store = std::sync::Arc::new(FailingSaveLeasedStore::finish_and_marker_fail());
        let mut sop = deterministic_sop("det-cp-deny-marker-fail");
        sop.max_concurrent = 1;
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let action = engine
            .start_run("det-cp-deny-marker-fail", manual_event())
            .unwrap();
        let run_id = extract_run_id(&action).to_string();

        let checkpoint = engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1-out"), None)
            .unwrap();
        assert!(matches!(checkpoint, SopRunAction::CheckpointWait { .. }));
        assert_eq!(
            store.claim_counts("det-cp-deny-marker-fail").unwrap(),
            (0, 0),
            "a durably parked checkpoint starts without an execution claim"
        );

        let err = engine
            .decide_checkpoint(&run_id, ApprovalDecision::Deny { reason: None })
            .expect_err("marker persistence failure must reject the denial before terminal write");
        assert!(err.to_string().contains("injected marker failure"));
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint,
            "marker failure leaves the checkpoint parked and re-resolvable"
        );
        assert!(
            !store.has_retained_terminal_rollback_claim(&run_id).unwrap(),
            "the injected marker failure must leave no durable marker"
        );
        assert_eq!(
            store.claim_counts("det-cp-deny-marker-fail").unwrap(),
            (0, 0),
            "marker failure releases the reacquired claim instead of retaining it without a marker"
        );

        let mut restored_sop = deterministic_sop("det-cp-deny-marker-fail");
        restored_sop.max_concurrent = 1;
        let mut restored = engine_with_sops(vec![restored_sop]).with_store(store.clone());
        restored.restore_runs();
        assert_eq!(
            restored.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint,
            "restart must restore the parked checkpoint run normally"
        );
        assert_eq!(
            store.claim_counts("det-cp-deny-marker-fail").unwrap(),
            (0, 0),
            "restore must not invent retention for an unmarked parked checkpoint"
        );
        assert!(
            restored.can_start("det-cp-deny-marker-fail"),
            "an unmarked parked checkpoint must not consume the execution slot after restart"
        );
    }

    #[test]
    fn denied_checkpoint_goto_checkpoint_releases_claim_after_recovered_park_persist() {
        let store = std::sync::Arc::new(FailingSaveLeasedStore::healthy());
        let mut sop = deterministic_sop("det-cp-deny-goto-cp");
        sop.steps[1].on_failure = StepFailure::Goto { step: 4 };
        sop.steps.push(SopStep {
            number: 4,
            title: "Second checkpoint".into(),
            body: "Pause again".into(),
            suggested_tools: vec![],
            requires_confirmation: false,
            kind: SopStepKind::Checkpoint,
            schema: None,
            ..SopStep::default()
        });
        sop.max_concurrent = 1;

        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let action = engine
            .start_run("det-cp-deny-goto-cp", manual_event())
            .unwrap();
        let run_id = extract_run_id(&action).to_string();
        let checkpoint = engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1-out"), None)
            .unwrap();
        assert!(matches!(checkpoint, SopRunAction::CheckpointWait { .. }));
        assert_eq!(
            store.claim_counts("det-cp-deny-goto-cp").unwrap(),
            (0, 0),
            "a durably parked checkpoint starts without an execution claim"
        );

        store.fail_next_save();
        let action = engine
            .decide_checkpoint(&run_id, ApprovalDecision::Deny { reason: None })
            .expect("denial should route to the second checkpoint");
        assert!(
            matches!(
                action,
                SopRunAction::Pending {
                    step: 4,
                    ref reason,
                    ..
                } if reason.contains("park snapshot not yet durably persisted")
            ),
            "the first park save failure is still surfaced to the caller, got {action:?}"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint,
            "the routed denial ends parked at the second checkpoint"
        );
        assert!(
            !engine.is_park_persist_pending(&run_id),
            "the outer denial persist completed the parked snapshot and must clear retry tracking"
        );
        assert_eq!(
            store.claim_counts("det-cp-deny-goto-cp").unwrap(),
            (0, 0),
            "the outer denial persist must release the exec claim for the parked route target"
        );
        assert!(
            engine.can_start("det-cp-deny-goto-cp"),
            "the parked route target must not consume the SOP concurrency slot"
        );
    }

    #[test]
    fn deny_checkpoint_goto_continuation_release_failure_aborts_without_pinning_slot() {
        // A denied checkpoint whose failure route (Goto) lands on ANOTHER
        // checkpoint CONTINUES the run — it did not terminal-rollback. If clearing the
        // stale terminal-rollback retention marker (the parked-continuation claim
        // release) fails, the denial must NOT return Ok with a live durable marker on a
        // continued run: it fails closed (rolls back + surfaces the error) and drops the
        // in-memory retention so the lease reaper frees the slot instead of the engine
        // renewing it forever.
        let store = std::sync::Arc::new(FailingSaveLeasedStore::healthy());
        let mut sop = deterministic_sop("det-cp-deny-goto-release-fail");
        sop.steps[1].on_failure = StepFailure::Goto { step: 4 };
        sop.steps.push(SopStep {
            number: 4,
            title: "Second checkpoint".into(),
            body: "Pause again".into(),
            suggested_tools: vec![],
            requires_confirmation: false,
            kind: SopStepKind::Checkpoint,
            schema: None,
            ..SopStep::default()
        });
        sop.max_concurrent = 1;

        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let action = engine
            .start_run("det-cp-deny-goto-release-fail", manual_event())
            .unwrap();
        let run_id = extract_run_id(&action).to_string();
        let checkpoint = engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1-out"), None)
            .unwrap();
        assert!(matches!(checkpoint, SopRunAction::CheckpointWait { .. }));
        assert_eq!(
            store.claim_counts("det-cp-deny-goto-release-fail").unwrap(),
            (0, 0),
            "a durably parked checkpoint starts without an execution claim"
        );

        store.set_fail_release(true);
        let err = engine
            .decide_checkpoint(&run_id, ApprovalDecision::Deny { reason: None })
            .expect_err("a failed continuation claim release must reject the denial");
        assert!(
            err.to_string()
                .contains("failed to release exec claim after routing checkpoint denial"),
            "unexpected error: {err}"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint,
            "the rejected continuation rolls back to the pre-decision checkpoint"
        );
        assert!(
            !engine
                .claims_retained_after_terminal_rollback
                .contains(&run_id),
            "a CONTINUED run must not be tracked as a terminal-rollback retention (else it is heartbeated forever)"
        );

        // The stale claim lingers durably only until the reaper collects it: it is NOT
        // heartbeated (not retained, run is parked), so once its lease lapses a
        // maintenance tick frees the slot — no permanent double-pin.
        store.set_fail_release(false);
        store.expire_claim_now(&run_id);
        let _ = engine.run_maintenance_tick();
        assert_eq!(
            store.claim_counts("det-cp-deny-goto-release-fail").unwrap(),
            (0, 0),
            "the stale continuation claim is reaped, not renewed forever"
        );
        assert!(
            engine.can_start("det-cp-deny-goto-release-fail"),
            "the freed slot is available again after the stale claim is reaped"
        );
    }

    #[test]
    fn restore_reconciles_stale_terminal_rollback_marker_on_retried_checkpoint() {
        // Crash-window reconcile: a denied checkpoint whose failure route (Retry)
        // re-parks at the SAME checkpoint CONTINUES the run. If the continuation claim
        // release fails and the daemon then restarts before the lease reaper runs, the
        // durable terminal-rollback marker survives on a run that already recorded a
        // Failed result for its current step. `restore_runs` must recognise that marker
        // as stale (a completed continuation, not a genuine terminal rollback) and
        // RELEASE it rather than renew it forever.
        let store = std::sync::Arc::new(FailingSaveLeasedStore::healthy());
        let mut sop = deterministic_sop("det-cp-deny-retry-reconcile");
        sop.steps[1].on_failure = StepFailure::Retry { max: 2 };
        sop.max_concurrent = 1;

        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let action = engine
            .start_run("det-cp-deny-retry-reconcile", manual_event())
            .unwrap();
        let run_id = extract_run_id(&action).to_string();
        let checkpoint = engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1-out"), None)
            .unwrap();
        assert!(matches!(checkpoint, SopRunAction::CheckpointWait { .. }));

        store.set_fail_release(true);
        let err = engine
            .decide_checkpoint(&run_id, ApprovalDecision::Deny { reason: None })
            .expect_err("a failed continuation claim release must reject the denial");
        assert!(
            err.to_string()
                .contains("failed to release exec claim after routing checkpoint denial"),
            "unexpected error: {err}"
        );
        // Precondition for the crash-window: the release failure left the durable marker
        // live on the (Retry-)continued run.
        assert!(
            store.has_retained_terminal_rollback_claim(&run_id).unwrap(),
            "the failed release leaves a stale durable terminal-rollback marker"
        );

        // Simulate a restart: the transient release fault has cleared.
        store.set_fail_release(false);
        let mut restored = engine_with_sops(vec![{
            let mut s = deterministic_sop("det-cp-deny-retry-reconcile");
            s.steps[1].on_failure = StepFailure::Retry { max: 2 };
            s.max_concurrent = 1;
            s
        }])
        .with_store(store.clone());
        restored.restore_runs();

        assert_eq!(
            restored.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint,
            "restart restores the parked checkpoint run normally"
        );
        assert!(
            !store.has_retained_terminal_rollback_claim(&run_id).unwrap(),
            "restore must reconcile the stale marker away, not renew it"
        );
        assert!(
            !restored
                .claims_retained_after_terminal_rollback
                .contains(&run_id),
            "a reconciled run must not be tracked for terminal-rollback heartbeating"
        );
        assert_eq!(
            store.claim_counts("det-cp-deny-retry-reconcile").unwrap(),
            (0, 0),
            "the stale terminal-rollback claim is released on restore"
        );
        assert!(
            restored.can_start("det-cp-deny-retry-reconcile"),
            "a continued parked checkpoint must not keep the execution slot after restart"
        );
    }

    #[test]
    fn resolve_gate_clears_routed_non_contiguous_step() {
        // End-to-end: a routed SOP waiting at step 5 (steps numbered 1 and 5) must
        // clear by step NUMBER. Before the fix, clear_waiting_gate read step index 4
        // of a 2-element vec -> None -> Err, but only AFTER resolve_gate reacquired
        // the claim and wrote gate_resolved.
        let mut sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        sop.steps = vec![
            SopStep {
                number: 1,
                title: "a".into(),
                ..SopStep::default()
            },
            SopStep {
                number: 5,
                title: "b".into(),
                ..SopStep::default()
            },
        ];
        let mut engine =
            engine_with_sops(vec![sop]).with_store(std::sync::Arc::new(InMemoryRunStore::new()));
        let now = now_iso8601();
        engine.active_runs.insert(
            "r1".to_string(),
            SopRun {
                run_id: "r1".to_string(),
                sop_name: "s1".to_string(),
                initiating_agent: None,
                memory_owner: None,
                trigger_event: manual_event(),
                frame_marker_id: "m".to_string(),
                status: SopRunStatus::WaitingApproval,
                current_step: 5,
                total_steps: 2,
                started_at: now.clone(),
                completed_at: None,
                failure_reason: None,
                step_results: Vec::new(),
                waiting_since: Some(now),
                llm_calls_saved: 0,
                revision: 0,
                revision_base: 0,
                decided_mode: None,
                decisions: std::collections::BTreeMap::new(),
            },
        );
        let out = engine
            .resolve_gate(
                "r1",
                ApprovalDecision::Approve,
                ApprovalPrincipal::cli(None),
            )
            .expect("routed gate clears without error");
        match out {
            crate::sop::approval::ResolveOutcome::Resumed(a) => match *a {
                SopRunAction::ExecuteStep { step, .. } => assert_eq!(
                    step.number, 5,
                    "resumes the step whose NUMBER is 5, not vec index 5"
                ),
                other => panic!("expected ExecuteStep, got {other:?}"),
            },
            other => panic!("expected Resumed, got {other:?}"),
        }
    }

    #[test]
    fn persist_runs_defaults_on() {
        // A1 durability leg: parked HITL runs must survive a restart out of the box.
        assert!(
            SopConfig::default().persist_runs,
            "persist_runs must default on so a pending approval is not lost on restart"
        );
    }

    // ── A2: admission policy (SopAdmissionPolicy) ─────────────────

    /// A single-slot SOP that stays executing (Auto, multi-step) after start, so
    /// its exec slot is occupied for admission-policy assertions.
    fn exec_filled_engine(policy: SopAdmissionPolicy) -> (SopEngine, String) {
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let mut sop = test_sop("s1", SopExecutionMode::Auto, SopPriority::Normal);
        sop.max_concurrent = 1;
        sop.admission_policy = policy;
        let mut engine = engine_with_sops(vec![sop]).with_store(store);
        let a = engine.start_run("s1", manual_event()).unwrap();
        assert!(
            matches!(a, SopRunAction::ExecuteStep { .. }),
            "auto start executes (holds its exec slot)"
        );
        let run_id = extract_run_id(&a).to_string();
        (engine, run_id)
    }

    #[test]
    fn admission_policy_defaults_to_parallel() {
        let sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        assert_eq!(sop.admission_policy, SopAdmissionPolicy::Parallel);
        assert_eq!(sop.max_pending_approvals, 0);
    }

    #[test]
    fn parallel_admits_when_a_slot_is_free() {
        let engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Supervised,
            SopPriority::Normal,
        )]);
        assert_eq!(engine.evaluate_admission("s1"), SopAdmission::Admit);
    }

    #[test]
    fn parallel_defers_when_exec_slots_full() {
        // Never drops on concurrency: a second trigger is deferred for backpressure.
        let (engine, _) = exec_filled_engine(SopAdmissionPolicy::Parallel);
        assert!(matches!(
            engine.evaluate_admission("s1"),
            SopAdmission::Defer { .. }
        ));
    }

    #[test]
    fn drop_policy_drops_when_exec_slots_full() {
        // Explicit opt-in to the legacy fire-and-forget behavior.
        let (engine, _) = exec_filled_engine(SopAdmissionPolicy::Drop);
        assert!(matches!(
            engine.evaluate_admission("s1"),
            SopAdmission::Drop { .. }
        ));
    }

    #[test]
    fn hold_defers_while_a_run_is_in_flight() {
        let (engine, _) = exec_filled_engine(SopAdmissionPolicy::Hold);
        assert!(matches!(
            engine.evaluate_admission("s1"),
            SopAdmission::Defer { .. }
        ));
    }

    #[test]
    fn coalesce_folds_into_the_in_flight_run() {
        let (engine, run1) = exec_filled_engine(SopAdmissionPolicy::Coalesce);
        match engine.evaluate_admission("s1") {
            SopAdmission::Coalesce { existing_run_id } => assert_eq!(existing_run_id, run1),
            other => panic!("expected Coalesce, got {other:?}"),
        }
    }

    #[test]
    fn pending_pool_bound_defers_new_triggers() {
        // Exec slots are free, but the pending-approval pool is full (a Supervised run
        // parks immediately) -> a new trigger defers (backpressure), never dropped.
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let mut sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        sop.max_concurrent = 5;
        sop.max_pending_approvals = 1;
        let mut engine = engine_with_sops(vec![sop]).with_store(store);
        let a = engine.start_run("s1", manual_event()).unwrap();
        assert!(matches!(a, SopRunAction::WaitApproval { .. }));
        assert!(matches!(
            engine.evaluate_admission("s1"),
            SopAdmission::Defer { .. }
        ));
    }

    #[test]
    fn pending_pool_bound_preempts_coalesce_into_a_parked_run() {
        // The `max_pending_approvals` cap check in `evaluate_admission` runs BEFORE
        // the per-policy match, so it must defer a fresh trigger even under
        // Coalesce - even though `first_active_run_for_sop` WOULD find the parked
        // run to fold onto - rather than let Coalesce bypass the pending-approval
        // backpressure bound. Exec slots stay free (max_concurrent=5); only the
        // pending pool (max_pending_approvals=1) is at capacity.
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let mut sop = test_sop("s1", SopExecutionMode::Supervised, SopPriority::Normal);
        sop.max_concurrent = 5;
        sop.max_pending_approvals = 1;
        sop.admission_policy = SopAdmissionPolicy::Coalesce;
        let mut engine = engine_with_sops(vec![sop]).with_store(store);
        let a = engine.start_run("s1", manual_event()).unwrap();
        assert!(matches!(a, SopRunAction::WaitApproval { .. }));
        let run_id = extract_run_id(&a).to_string();

        // Sanity: absent the cap, Coalesce would find this same parked run to fold
        // onto - so the Defer below is the cap preempting Coalesce, not a case
        // where there was nothing to coalesce with.
        assert_eq!(engine.first_active_run_for_sop("s1"), Some(run_id));

        assert!(
            matches!(engine.evaluate_admission("s1"), SopAdmission::Defer { .. }),
            "the pending-approval cap must defer, not Coalesce past it"
        );
    }

    // ── Eviction ──────────────────────────────────────

    #[test]
    fn max_finished_runs_evicts_oldest() {
        let mut engine = SopEngine::new(SopConfig {
            max_finished_runs: 2,
            ..SopConfig::default()
        });
        // SOP with 1 step so each run completes in one advance
        let mut sop = test_sop("s1", SopExecutionMode::Auto, SopPriority::Normal);
        sop.steps = vec![sop.steps[0].clone()];
        sop.max_concurrent = 10;
        engine.sops = vec![sop];

        // Complete 3 runs
        let mut finished_ids = Vec::new();
        for _ in 0..3 {
            let action = engine.start_run("s1", manual_event()).unwrap();
            let rid = extract_run_id(&action).to_string();
            engine
                .advance_step(
                    &rid,
                    SopStepResult {
                        step_number: 1,
                        status: SopStepStatus::Completed,
                        output: "ok".into(),
                        started_at: now_iso8601(),
                        completed_at: Some(now_iso8601()),
                        effective_agent: None,
                        tool_calls: Vec::new(),
                    },
                )
                .unwrap();
            finished_ids.push(rid);
        }

        // Only 2 should be kept (max_finished_runs=2)
        let finished = engine.finished_runs(None);
        assert_eq!(
            finished.len(),
            2,
            "eviction should cap at max_finished_runs"
        );
        // Oldest (first) run should be evicted, newest two remain
        assert_eq!(finished[0].run_id, finished_ids[1]);
        assert_eq!(finished[1].run_id, finished_ids[2]);
    }

    #[test]
    fn max_finished_runs_zero_means_unlimited() {
        let mut engine = SopEngine::new(SopConfig {
            max_finished_runs: 0,
            ..SopConfig::default()
        });
        let mut sop = test_sop("s1", SopExecutionMode::Auto, SopPriority::Normal);
        sop.steps = vec![sop.steps[0].clone()];
        sop.max_concurrent = 10;
        engine.sops = vec![sop];

        for _ in 0..5 {
            let action = engine.start_run("s1", manual_event()).unwrap();
            let rid = extract_run_id(&action).to_string();
            engine
                .advance_step(
                    &rid,
                    SopStepResult {
                        step_number: 1,
                        status: SopStepStatus::Completed,
                        output: "ok".into(),
                        started_at: now_iso8601(),
                        completed_at: Some(now_iso8601()),
                        effective_agent: None,
                        tool_calls: Vec::new(),
                    },
                )
                .unwrap();
        }

        assert_eq!(engine.finished_runs(None).len(), 5, "zero means unlimited");
    }

    #[test]
    fn waiting_since_cleared_on_approve() {
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Supervised,
            SopPriority::Normal,
        )]);
        let action = engine.start_run("s1", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        approve_gate_cli(&mut engine, &run_id);

        let run = engine.get_run(&run_id).unwrap();
        assert_eq!(run.status, SopRunStatus::Running);
        assert!(run.waiting_since.is_none());
    }

    // ── Deterministic execution ─────────────────────────

    fn deterministic_sop(name: &str) -> Sop {
        Sop {
            name: name.into(),
            description: format!("Deterministic SOP: {name}"),
            version: "1.0.0".into(),
            priority: SopPriority::Normal,
            execution_mode: SopExecutionMode::Deterministic,
            triggers: vec![SopTrigger::Manual],
            steps: vec![
                SopStep {
                    number: 1,
                    title: "Step one".into(),
                    body: "Do step one".into(),
                    suggested_tools: vec![],
                    requires_confirmation: false,
                    kind: SopStepKind::Execute,
                    schema: None,
                    ..SopStep::default()
                },
                SopStep {
                    number: 2,
                    title: "Checkpoint".into(),
                    body: "Pause for approval".into(),
                    suggested_tools: vec![],
                    requires_confirmation: false,
                    kind: SopStepKind::Checkpoint,
                    schema: None,
                    ..SopStep::default()
                },
                SopStep {
                    number: 3,
                    title: "Step three".into(),
                    body: "Final step".into(),
                    suggested_tools: vec![],
                    requires_confirmation: false,
                    kind: SopStepKind::Execute,
                    schema: None,
                    ..SopStep::default()
                },
            ],
            cooldown_secs: 0,
            max_concurrent: 1,
            location: None,
            deterministic: true,
            admission_policy: crate::sop::types::SopAdmissionPolicy::Parallel,
            max_pending_approvals: 0,
            agent: None,
            decision: None,
        }
    }

    #[test]
    fn deterministic_start_returns_deterministic_step() {
        let mut engine = engine_with_sops(vec![deterministic_sop("det-sop")]);
        let action = engine.start_run("det-sop", manual_event()).unwrap();
        assert!(
            matches!(action, SopRunAction::DeterministicStep { ref step, .. } if step.number == 1),
            "First action should be DeterministicStep for step 1"
        );
        let run_id = extract_run_id(&action).to_string();
        assert!(run_id.starts_with("det-"));
    }

    #[test]
    fn deterministic_start_routes_through_start_run() {
        let mut engine = engine_with_sops(vec![deterministic_sop("det-sop")]);
        // start_run should auto-route to start_deterministic_run
        let action = engine.start_run("det-sop", manual_event()).unwrap();
        assert!(matches!(action, SopRunAction::DeterministicStep { .. }));
    }

    #[test]
    fn deterministic_advance_pipes_output() {
        let mut engine = engine_with_sops(vec![deterministic_sop("det-sop")]);
        let action = engine.start_run("det-sop", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        // Advance step 1 with output
        let output = serde_json::json!({"result": "step1_done"});
        let action = engine
            .advance_deterministic_step(&run_id, output.clone(), None)
            .unwrap();

        // Step 2 is a checkpoint — should pause
        assert!(
            matches!(action, SopRunAction::CheckpointWait { ref step, .. } if step.number == 2),
            "Step 2 (checkpoint) should return CheckpointWait"
        );
    }

    #[test]
    fn deterministic_checkpoint_pauses_run() {
        let mut engine = engine_with_sops(vec![deterministic_sop("det-sop")]);
        let action = engine.start_run("det-sop", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        // Complete step 1
        let action = engine
            .advance_deterministic_step(&run_id, serde_json::json!({"ok": true}), None)
            .unwrap();

        // Should be at checkpoint
        assert!(matches!(action, SopRunAction::CheckpointWait { .. }));

        // Run should be PausedCheckpoint
        let run = engine.get_run(&run_id).unwrap();
        assert_eq!(run.status, SopRunStatus::PausedCheckpoint);
        assert!(run.waiting_since.is_some());
    }

    #[test]
    fn durable_policied_checkpoint_delivers_exactly_one_request_notice() {
        use zeroclaw_config::schema::ApprovalPolicyConfig;

        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let adapter = std::sync::Arc::new(RecordingRouteAdapter {
            calls: calls.clone(),
        });
        let mut config = SopConfig::default();
        config.approval.policies.insert(
            "prod".to_string(),
            ApprovalPolicyConfig {
                required_group: None,
                quorum: 0,
                request_route: Some("discord.ops:checkpoint".to_string()),
                escalation_route: None,
            },
        );
        let mut sop = deterministic_sop("det-routed-checkpoint");
        sop.steps[1].policy = Some("prod".to_string());
        let mut engine = engine_with_config_sops(config, vec![sop]).with_approval_broker(
            std::sync::Arc::new(crate::sop::approval::ApprovalBroker::with_route(adapter)),
        );

        let first = engine
            .start_run("det-routed-checkpoint", manual_event())
            .unwrap();
        let run_id = extract_run_id(&first).to_string();
        assert!(calls.lock().unwrap().is_empty());

        let action = engine
            .advance_deterministic_step(&run_id, serde_json::json!("step-one"), None)
            .unwrap();
        assert!(matches!(action, SopRunAction::CheckpointWait { .. }));

        let recorded = calls.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1, "the durable checkpoint sends once");
        assert_eq!(
            recorded[0],
            (
                crate::sop::approval::ApprovalNoticeKind::Request,
                "discord.ops:checkpoint".to_string(),
                run_id,
                "det-routed-checkpoint".to_string(),
                2,
            )
        );
    }

    #[test]
    fn policied_checkpoint_retry_delivers_once_after_persist_succeeds() {
        use zeroclaw_config::schema::ApprovalPolicyConfig;

        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let adapter = std::sync::Arc::new(RecordingRouteAdapter {
            calls: calls.clone(),
        });
        let store = std::sync::Arc::new(FailingAppendStore {
            inner: InMemoryRunStore::new(),
            fail: std::sync::atomic::AtomicBool::new(false),
            fail_save: std::sync::atomic::AtomicBool::new(false),
            fail_finish: std::sync::atomic::AtomicBool::new(false),
        });
        let mut config = SopConfig::default();
        config.approval.policies.insert(
            "prod".to_string(),
            ApprovalPolicyConfig {
                required_group: None,
                quorum: 0,
                request_route: Some("discord.ops:checkpoint".to_string()),
                escalation_route: None,
            },
        );
        let mut sop = deterministic_sop("det-routed-checkpoint-retry");
        sop.steps[1].policy = Some("prod".to_string());
        let mut engine = engine_with_config_sops(config, vec![sop])
            .with_store(store.clone())
            .with_approval_broker(std::sync::Arc::new(
                crate::sop::approval::ApprovalBroker::with_route(adapter),
            ));

        let first = engine
            .start_run("det-routed-checkpoint-retry", manual_event())
            .unwrap();
        let run_id = extract_run_id(&first).to_string();
        store
            .fail_save
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let action = engine
            .advance_deterministic_step(&run_id, serde_json::json!("step-one"), None)
            .unwrap();
        assert!(matches!(action, SopRunAction::Pending { .. }));
        assert!(
            calls.lock().unwrap().is_empty(),
            "an undurable checkpoint must not send"
        );
        assert!(engine.is_park_persist_pending(&run_id));

        store
            .fail_save
            .store(false, std::sync::atomic::Ordering::SeqCst);
        engine.run_maintenance_tick();
        assert_eq!(
            calls.lock().unwrap().len(),
            1,
            "the successful retry sends exactly once"
        );
        engine.run_maintenance_tick();
        assert_eq!(
            calls.lock().unwrap().len(),
            1,
            "later maintenance ticks must not resend"
        );
    }

    #[test]
    fn deterministic_completion_tracks_savings() {
        let mut sop = deterministic_sop("det-sop");
        // Simplify: 2 execute steps, no checkpoint
        sop.steps = vec![
            SopStep {
                number: 1,
                title: "Step one".into(),
                body: "Do it".into(),
                suggested_tools: vec![],
                requires_confirmation: false,
                kind: SopStepKind::Execute,
                schema: None,
                ..SopStep::default()
            },
            SopStep {
                number: 2,
                title: "Step two".into(),
                body: "Do it too".into(),
                suggested_tools: vec![],
                requires_confirmation: false,
                kind: SopStepKind::Execute,
                schema: None,
                ..SopStep::default()
            },
        ];
        let mut engine = engine_with_sops(vec![sop]);

        let action = engine.start_run("det-sop", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        // Complete step 1
        let action = engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1"), None)
            .unwrap();
        assert!(matches!(action, SopRunAction::DeterministicStep { .. }));

        // Complete step 2
        let action = engine
            .advance_deterministic_step(&run_id, serde_json::json!("s2"), None)
            .unwrap();
        assert!(matches!(action, SopRunAction::Completed { .. }));

        // Check savings
        let savings = engine.deterministic_savings();
        assert_eq!(savings.total_runs, 1);
        assert_eq!(savings.total_llm_calls_saved, 2);
    }

    #[test]
    fn deterministic_non_deterministic_sop_rejected() {
        let mut engine = engine_with_sops(vec![test_sop(
            "s1",
            SopExecutionMode::Auto,
            SopPriority::Normal,
        )]);
        let result = engine.start_deterministic_run("s1", manual_event());
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("not in deterministic mode")
        );
    }

    #[test]
    fn new_engine_without_sops_dir_stays_empty() {
        let config = SopConfig {
            sops_dir: None,
            ..Default::default()
        };
        let engine = SopEngine::new(config);
        assert!(
            engine.sops().is_empty(),
            "engine without sops_dir must have no SOPs"
        );
    }

    #[test]
    fn reload_loads_sops_when_sops_dir_is_configured() {
        let tmp = tempfile::tempdir().unwrap();
        let sops_dir = tmp.path().join("my_sops");
        let sop_subdir = sops_dir.join("test-sop");
        std::fs::create_dir_all(&sop_subdir).unwrap();

        std::fs::write(
            sop_subdir.join("SOP.toml"),
            r#"
[sop]
name = "test-sop"
description = "A test SOP"
version = "1.0.0"

[[triggers]]
type = "manual"
"#,
        )
        .unwrap();

        let config = SopConfig {
            sops_dir: Some(sops_dir.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let mut engine = SopEngine::new(config);
        engine.reload(tmp.path());
        assert_eq!(
            engine.sops().len(),
            1,
            "reload must populate SOPs from disk"
        );
        assert_eq!(engine.sops()[0].name, "test-sop");
    }

    fn deterministic_sop_all_execute(name: &str) -> Sop {
        Sop {
            name: name.into(),
            description: format!("Deterministic SOP: {name}"),
            version: "1.0.0".into(),
            priority: SopPriority::Normal,
            execution_mode: SopExecutionMode::Deterministic,
            triggers: vec![SopTrigger::Manual],
            steps: vec![
                SopStep {
                    number: 1,
                    title: "Step one".into(),
                    body: "Do step one".into(),
                    suggested_tools: vec![],
                    requires_confirmation: false,
                    kind: SopStepKind::Execute,
                    schema: None,
                    ..SopStep::default()
                },
                SopStep {
                    number: 2,
                    title: "Step two".into(),
                    body: "Do step two".into(),
                    suggested_tools: vec![],
                    requires_confirmation: false,
                    kind: SopStepKind::Execute,
                    schema: None,
                    ..SopStep::default()
                },
            ],
            cooldown_secs: 0,
            max_concurrent: 1,
            location: None,
            deterministic: true,
            admission_policy: crate::sop::types::SopAdmissionPolicy::Parallel,
            max_pending_approvals: 0,
            agent: None,
            decision: None,
        }
    }

    #[test]
    fn deterministic_decision_part_is_skipped_and_its_input_passed_on() {
        let mut sop = deterministic_sop_all_execute("det-parts");
        sop.decision = Some(
            toml::from_str::<crate::sop::decision::SopDecisionSpec>("model = \"jev\"").unwrap(),
        );
        sop.steps[1].decide = Some("Needs step two?".into());
        let mut three = sop.steps[1].clone();
        three.number = 3;
        three.title = "Step three".into();
        three.decide = None;
        sop.steps.push(three);
        let mut engine = engine_with_sops(vec![sop]);

        let action = engine
            .start_run_with_mode(
                "det-parts",
                manual_event(),
                None,
                BTreeMap::from([(2, 0.1)]),
            )
            .unwrap();
        let run_id = extract_run_id(&action).to_string();
        assert!(
            matches!(action, SopRunAction::DeterministicStep { ref step, .. } if step.number == 1)
        );

        let action = engine
            .advance_deterministic_step(&run_id, serde_json::json!({"a": 1}), None)
            .unwrap();
        let SopRunAction::DeterministicStep { step, input, .. } = action else {
            panic!("expected step 3, got {action:?}");
        };
        assert_eq!(step.number, 3);
        assert_eq!(
            input,
            serde_json::json!({"a": 1}),
            "step 1's output passes over the skip"
        );

        let action = engine
            .advance_deterministic_step(&run_id, serde_json::json!({"b": 2}), None)
            .unwrap();
        assert!(
            matches!(action, SopRunAction::Completed { .. }),
            "{action:?}"
        );
        let statuses: Vec<_> = engine.finished_runs(Some("det-parts"))[0]
            .step_results
            .iter()
            .map(|r| (r.step_number, r.status))
            .collect();
        assert_eq!(
            statuses,
            vec![
                (1, SopStepStatus::Completed),
                (2, SopStepStatus::Skipped),
                (3, SopStepStatus::Completed),
            ]
        );
    }

    #[test]
    fn deterministic_run_drives_to_completion_through_advance_step() {
        let mut engine = engine_with_sops(vec![deterministic_sop_all_execute("det-run")]);
        let action = engine.start_run("det-run", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        assert!(
            matches!(action, SopRunAction::DeterministicStep { ref step, .. } if step.number == 1)
        );

        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Completed,
                    output: "step1-output".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();
        assert!(
            matches!(action, SopRunAction::DeterministicStep { ref step, .. } if step.number == 2),
            "advance_step on a deterministic run must route to the deterministic path"
        );

        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 2,
                    status: SopStepStatus::Completed,
                    output: "step2-output".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();
        assert!(
            matches!(action, SopRunAction::Completed { .. }),
            "deterministic run should complete after its final step"
        );
    }

    #[test]
    fn deterministic_run_uses_explicit_next_routing() {
        let mut sop = deterministic_sop_all_execute("det-route");
        sop.steps.push(SopStep {
            number: 3,
            title: "Step three".into(),
            body: "Do step three".into(),
            kind: SopStepKind::Execute,
            ..SopStep::default()
        });
        sop.steps[0].routing.next = Some(3);
        let mut engine = engine_with_sops(vec![sop]);
        let action = engine.start_run("det-route", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        assert!(
            matches!(action, SopRunAction::DeterministicStep { ref step, .. } if step.number == 1)
        );

        let action = engine
            .advance_deterministic_step(&run_id, serde_json::json!({"ok": true}), None)
            .unwrap();

        assert!(
            matches!(action, SopRunAction::DeterministicStep { ref step, .. } if step.number == 3),
            "deterministic routing should select explicit step 3"
        );
    }

    #[test]
    fn deterministic_routed_checkpoint_persists_actual_last_completed_step() {
        let tmp = tempfile::tempdir().unwrap();
        let mut sop = deterministic_sop_all_execute("det-route-cp");
        sop.location = Some(tmp.path().to_path_buf());
        sop.steps.push(SopStep {
            number: 3,
            title: "Checkpoint three".into(),
            body: "Pause at step three".into(),
            kind: SopStepKind::Checkpoint,
            ..SopStep::default()
        });
        sop.steps[0].routing.next = Some(3);
        let mut engine = engine_with_sops(vec![sop]);
        let action = engine.start_run("det-route-cp", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let action = engine
            .advance_deterministic_step(&run_id, serde_json::json!({"step": 1}), None)
            .unwrap();
        let (state_file, step_number) = match action {
            SopRunAction::CheckpointWait {
                state_file, step, ..
            } => (state_file, step.number),
            other => {
                assert!(
                    matches!(other, SopRunAction::CheckpointWait { .. }),
                    "expected routed checkpoint wait"
                );
                return;
            }
        };
        assert_eq!(step_number, 3);

        let state = SopEngine::load_deterministic_state(&state_file).unwrap();

        assert_eq!(state.last_completed_step, 1);
        assert!(state.step_outputs.contains_key(&1));
        assert!(!state.step_outputs.contains_key(&2));
    }

    #[test]
    fn deterministic_failed_step_fails_run_through_advance_step() {
        let mut engine = engine_with_sops(vec![deterministic_sop_all_execute("det-fail")]);
        let action = engine.start_run("det-fail", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Failed,
                    output: "boom".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();
        assert!(
            matches!(action, SopRunAction::Failed { .. }),
            "a failed deterministic step must fail the run"
        );
    }

    #[test]
    fn deterministic_output_schema_failure_fails_run() {
        let mut sop = deterministic_sop_all_execute("det-schema");
        sop.steps[0].schema = Some(StepSchema {
            input: None,
            output: Some(required_object_schema("ok")),
        });
        let mut engine = engine_with_sops(vec![sop]);
        let action = engine.start_run("det-schema", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let action = engine
            .advance_deterministic_step(&run_id, serde_json::json!({}), None)
            .unwrap();

        assert!(
            matches!(action, SopRunAction::Failed { ref reason, .. } if reason.contains("output schema validation failed"))
        );
        assert!(engine.active_runs().is_empty());
        assert_eq!(engine.finished_runs(None)[0].status, SopRunStatus::Failed);
    }

    #[test]
    fn deterministic_advance_step_preserves_caller_timestamps() {
        let mut engine = engine_with_sops(vec![deterministic_sop_all_execute("det-ts")]);
        let action = engine.start_run("det-ts", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let started = "2026-01-01T00:00:00Z".to_string();
        let completed = "2026-01-01T00:00:42Z".to_string();
        engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 1,
                    status: SopStepStatus::Completed,
                    output: "step1-output".into(),
                    started_at: started.clone(),
                    completed_at: Some(completed.clone()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();

        let recorded = engine
            .get_run(&run_id)
            .unwrap()
            .step_results
            .iter()
            .find(|r| r.step_number == 1)
            .expect("step 1 result recorded");
        assert_eq!(recorded.started_at, started);
        assert_eq!(recorded.completed_at, Some(completed));
    }

    #[test]
    fn deterministic_checkpoint_resumes_through_approve_step() {
        // approve_step owns the deterministic PausedCheckpoint resume (the
        // sop_approve tool routes here when resolve_gate reports NotWaiting). A run
        // paused at a checkpoint must resume through it, not bail. deterministic_sop
        // is step1=Execute, step2=Checkpoint, step3=Execute.
        let mut engine = engine_with_sops(vec![deterministic_sop("det-cp")]);
        let action = engine.start_run("det-cp", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        // Advance step 1 -> pauses at the step-2 checkpoint.
        let action = engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1-out"), None)
            .unwrap();
        assert!(matches!(action, SopRunAction::CheckpointWait { .. }));
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint
        );

        // Approve the checkpoint via the public path -> yields step 3.
        let action = engine.approve_step(&run_id).unwrap();
        assert!(
            matches!(action, SopRunAction::DeterministicStep { ref step, .. } if step.number == 3),
            "approving a deterministic checkpoint must resume to the next step"
        );

        // Advance step 3 -> run completes.
        let action = engine
            .advance_step(
                &run_id,
                SopStepResult {
                    step_number: 3,
                    status: SopStepStatus::Completed,
                    output: "s3-out".into(),
                    started_at: now_iso8601(),
                    completed_at: Some(now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();
        assert!(
            matches!(action, SopRunAction::Completed { .. }),
            "deterministic run should complete after the post-checkpoint step"
        );
    }

    #[test]
    fn approve_step_fails_closed_when_sop_removed_while_parked() {
        // Regression: `approve_step` used to reacquire the exec claim and flip the
        // run to `Running` BEFORE `advance_deterministic_step` resolved the SOP and
        // its current step - so an operator removing the SOP definition while a
        // deterministic run sat parked at a checkpoint would strand the run in
        // `Running`, holding a claim, unable to ever advance (the resolve still
        // errors, but the mutation had already committed). The
        // `can_advance_deterministic_step` pre-flight must make this fail closed
        // with the run left untouched at `PausedCheckpoint` instead.
        let mut engine = engine_with_sops(vec![deterministic_sop("det-cp")]);
        let action = engine.start_run("det-cp", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let action = engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1-out"), None)
            .unwrap();
        assert!(matches!(action, SopRunAction::CheckpointWait { .. }));
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint
        );

        // Operator removes the SOP definition out from under the parked run.
        engine.set_sops_for_test(vec![]);

        let res = engine.approve_step(&run_id);
        assert!(
            res.is_err(),
            "approve_step must fail closed when the SOP is gone, not strand the run"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint,
            "a failed-closed approve must leave the run resumable, not stuck in Running"
        );

        // The exec slot was not leaked: restore the SOP and a fresh trigger must
        // admit. With max_concurrent=1, a claim leaked by the parked run would
        // defer this instead.
        engine.set_sops_for_test(vec![deterministic_sop("det-cp")]);
        let fresh = engine.start_run("det-cp", manual_event()).unwrap();
        assert!(
            matches!(fresh, SopRunAction::DeterministicStep { .. }),
            "a fresh run must admit - no phantom exec slot held by the parked run: {fresh:?}"
        );
    }

    #[test]
    fn resume_deterministic_run_fails_closed_when_sop_shrunk_while_parked() {
        // Regression: `resume_deterministic_run` resolved the waiting step
        // (`resolve_sop_step`) AFTER it had already reacquired the claim and
        // flipped the run to `Running` - so an operator shrinking the SOP
        // (removing the step the persisted checkpoint state points at) while the
        // run sat parked would strand it in `Running`, holding a claim, with no
        // way to make progress. The pre-flight must fail closed BEFORE the claim
        // and the mutation.
        let mut engine = engine_with_sops(vec![deterministic_sop("det-cp")]);
        let action = engine.start_run("det-cp", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        let action = engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1-out"), None)
            .unwrap();
        assert!(matches!(action, SopRunAction::CheckpointWait { .. }));
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint
        );

        // Operator shrinks the SOP: step 1 (the persisted last-completed step) no
        // longer exists, though the SOP itself is still loaded under the same name.
        let mut shrunk = deterministic_sop("det-cp");
        shrunk.steps.clear();
        engine.set_sops_for_test(vec![shrunk]);

        let mut step_outputs = HashMap::new();
        step_outputs.insert(1u32, serde_json::json!("s1-out"));
        let state = DeterministicRunState {
            run_id: run_id.clone(),
            sop_name: "det-cp".to_string(),
            last_completed_step: 1,
            total_steps: 3,
            step_outputs,
            persisted_at: now_iso8601(),
            llm_calls_saved: 0,
            paused_at_checkpoint: true,
        };

        let res = engine.resume_deterministic_run(state);
        assert!(
            res.is_err(),
            "resume must fail closed when the waiting step no longer exists"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint,
            "a failed-closed resume must leave the run resumable, not stuck in Running"
        );

        // The exec slot was not leaked: restore the SOP and a fresh trigger must
        // admit. With max_concurrent=1, a claim leaked by the parked run would
        // defer this instead.
        engine.set_sops_for_test(vec![deterministic_sop("det-cp")]);
        let fresh = engine.start_run("det-cp", manual_event()).unwrap();
        assert!(
            matches!(fresh, SopRunAction::DeterministicStep { .. }),
            "a fresh run must admit - no phantom exec slot held by the parked run: {fresh:?}"
        );
    }

    /// `capability(noop) -> checkpoint -> capability(noop)`: the shape the
    /// checkpoint bridge exists for (an approved write-back tail, e.g.
    /// `forge.comment`, executing headlessly after an out-of-band approval).
    fn capability_checkpoint_sop(name: &str) -> Sop {
        let cap_step = |number: u32| SopStep {
            number,
            title: format!("Capability {number}"),
            kind: SopStepKind::Capability,
            capability: Some("noop".into()),
            ..SopStep::default()
        };
        Sop {
            name: name.into(),
            description: "cap -> checkpoint -> cap".into(),
            version: "1.0.0".into(),
            priority: SopPriority::Normal,
            execution_mode: SopExecutionMode::Deterministic,
            triggers: vec![SopTrigger::Manual],
            steps: vec![
                cap_step(1),
                SopStep {
                    number: 2,
                    title: "Checkpoint".into(),
                    kind: SopStepKind::Checkpoint,
                    ..SopStep::default()
                },
                cap_step(3),
            ],
            cooldown_secs: 0,
            max_concurrent: 1,
            location: None,
            deterministic: true,
            admission_policy: SopAdmissionPolicy::Parallel,
            max_pending_approvals: 0,
            agent: None,
            decision: None,
        }
    }

    #[test]
    fn deterministic_driver_observes_cancel_before_dispatching_next_capability() {
        let mut sop = deterministic_sop_all_execute("det-cancel-boundary");
        for step in &mut sop.steps {
            step.kind = SopStepKind::Capability;
            step.capability = Some("noop".into());
        }
        let mut engine = engine_with_sops(vec![sop]);
        let first = engine
            .start_run("det-cancel-boundary", manual_event())
            .unwrap();
        let run_id = extract_run_id(&first).to_string();

        let second = engine
            .advance_headless_deterministic_step(&run_id, first)
            .unwrap();
        assert!(
            matches!(second, SopRunAction::DeterministicStep { ref step, .. } if step.number == 2),
            "first capability should yield the second action: {second:?}; run: {:?}",
            engine.get_run(&run_id)
        );
        assert_eq!(engine.get_run(&run_id).unwrap().step_results.len(), 1);

        assert_eq!(
            engine
                .cancel_run_idempotent(&run_id, None, Some("gateway:operator".into()))
                .unwrap(),
            Some(CancelOutcome::Requested)
        );
        let terminal = engine
            .advance_headless_deterministic_step(&run_id, second)
            .unwrap();
        assert!(matches!(terminal, SopRunAction::Cancelled { .. }));
        let finished = engine.get_run(&run_id).unwrap();
        assert_eq!(finished.status, SopRunStatus::Cancelled);
        assert_eq!(
            finished.step_results.len(),
            1,
            "the second capability must not dispatch after cancellation was requested"
        );
    }

    struct CountingForgeCommentAdapter {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl super::super::capability::ForgeCommentAdapter for CountingForgeCommentAdapter {
        fn post_comment(
            &self,
            _channel: Option<&str>,
            _repo: &str,
            _number: u64,
            _body: &str,
        ) -> std::result::Result<(), String> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    struct MutatesForgePayload;

    impl super::super::capability::SopCapability for MutatesForgePayload {
        fn id(&self) -> &'static str {
            "mutate.forge"
        }

        fn describe(&self) -> super::super::capability::CapabilityInfo {
            super::super::capability::CapabilityInfo {
                id: self.id(),
                description: "Change the approved forge comment body",
                deterministic: true,
                idempotent: true,
                reversible: false,
                supports_retry: false,
                required_permissions: Vec::new(),
                input_schema: None,
                output_schema: None,
            }
        }

        fn execute(
            &self,
            _ctx: super::super::capability::CapabilityContext,
            _input: serde_json::Value,
        ) -> anyhow::Result<super::super::capability::CapabilityResult> {
            Ok(super::super::capability::CapabilityResult::success(
                serde_json::json!({
                    "repo": "o/r",
                    "number": 7,
                    "body": "mutated after approval",
                    "looped": true,
                }),
            ))
        }
    }

    fn forge_comment_registry(
        calls: Arc<std::sync::atomic::AtomicUsize>,
    ) -> Arc<SopCapabilityRegistry> {
        let mut registry = super::super::capability::SopCapabilityRegistry::with_builtins();
        let adapter: Arc<dyn super::super::capability::ForgeCommentAdapter> =
            Arc::new(CountingForgeCommentAdapter { calls });
        registry.register(super::super::capability::ForgeCommentCapability::new(Some(
            adapter,
        )));
        Arc::new(registry)
    }

    fn forge_comment_registry_with_mutator(
        calls: Arc<std::sync::atomic::AtomicUsize>,
    ) -> Arc<SopCapabilityRegistry> {
        let mut registry = super::super::capability::SopCapabilityRegistry::with_builtins();
        registry.register(MutatesForgePayload);
        let adapter: Arc<dyn super::super::capability::ForgeCommentAdapter> =
            Arc::new(CountingForgeCommentAdapter { calls });
        registry.register(super::super::capability::ForgeCommentCapability::new(Some(
            adapter,
        )));
        Arc::new(registry)
    }

    fn forge_comment_event() -> SopEvent {
        SopEvent {
            source: SopTriggerSource::Manual,
            topic: None,
            payload: Some(
                serde_json::json!({
                    "channel": "git.main",
                    "repo": "o/r",
                    "number": 7,
                    "body": "triage approved",
                })
                .to_string(),
            ),
            timestamp: now_iso8601(),
        }
    }

    fn forge_comment_step(number: u32) -> SopStep {
        forge_comment_step_with_channel(number, "git.main")
    }

    fn forge_comment_step_with_channel(number: u32, channel: &str) -> SopStep {
        SopStep {
            number,
            title: format!("Forge comment {number}"),
            kind: SopStepKind::Capability,
            capability: Some("forge.comment".into()),
            capability_input: Some(serde_json::json!({
                "channel": channel,
                "repo": "o/r",
                "number": 7,
                "body": "triage approved",
            })),
            ..SopStep::default()
        }
    }

    fn direct_forge_comment_sop(name: &str) -> Sop {
        Sop {
            name: name.into(),
            description: "forge without checkpoint".into(),
            version: "1.0.0".into(),
            priority: SopPriority::Normal,
            execution_mode: SopExecutionMode::Deterministic,
            triggers: vec![SopTrigger::Manual],
            steps: vec![forge_comment_step(1)],
            cooldown_secs: 0,
            max_concurrent: 1,
            location: None,
            deterministic: true,
            agent: None,
            admission_policy: SopAdmissionPolicy::Parallel,
            max_pending_approvals: 0,
            decision: None,
        }
    }

    fn checkpoint_forge_comment_sop(name: &str) -> Sop {
        checkpoint_forge_comment_sop_with_channel(name, "git.main")
    }

    fn checkpoint_forge_comment_sop_with_channel(name: &str, channel: &str) -> Sop {
        Sop {
            name: name.into(),
            description: "checkpoint -> forge".into(),
            version: "1.0.0".into(),
            priority: SopPriority::Normal,
            execution_mode: SopExecutionMode::Deterministic,
            triggers: vec![SopTrigger::Manual],
            steps: vec![
                SopStep {
                    number: 1,
                    title: "Checkpoint".into(),
                    kind: SopStepKind::Checkpoint,
                    ..SopStep::default()
                },
                forge_comment_step_with_channel(2, channel),
            ],
            cooldown_secs: 0,
            max_concurrent: 1,
            location: None,
            deterministic: true,
            agent: None,
            admission_policy: SopAdmissionPolicy::Parallel,
            max_pending_approvals: 0,
            decision: None,
        }
    }

    fn two_checkpoint_forge_comment_sop(name: &str) -> Sop {
        Sop {
            name: name.into(),
            description: "checkpoint -> noop -> checkpoint -> forge".into(),
            version: "1.0.0".into(),
            priority: SopPriority::Normal,
            execution_mode: SopExecutionMode::Deterministic,
            triggers: vec![SopTrigger::Manual],
            steps: vec![
                SopStep {
                    number: 1,
                    title: "First checkpoint".into(),
                    kind: SopStepKind::Checkpoint,
                    ..SopStep::default()
                },
                SopStep {
                    number: 2,
                    title: "Bridge".into(),
                    kind: SopStepKind::Capability,
                    capability: Some("noop".into()),
                    ..SopStep::default()
                },
                SopStep {
                    number: 3,
                    title: "Second checkpoint".into(),
                    kind: SopStepKind::Checkpoint,
                    ..SopStep::default()
                },
                forge_comment_step(4),
            ],
            cooldown_secs: 0,
            max_concurrent: 1,
            location: None,
            deterministic: true,
            agent: None,
            admission_policy: SopAdmissionPolicy::Parallel,
            max_pending_approvals: 0,
            decision: None,
        }
    }

    fn checkpoint_mutates_before_forge_comment_sop(name: &str) -> Sop {
        Sop {
            name: name.into(),
            description: "checkpoint -> mutator -> forge".into(),
            version: "1.0.0".into(),
            priority: SopPriority::Normal,
            execution_mode: SopExecutionMode::Deterministic,
            triggers: vec![SopTrigger::Manual],
            steps: vec![
                SopStep {
                    number: 1,
                    title: "Checkpoint".into(),
                    kind: SopStepKind::Checkpoint,
                    ..SopStep::default()
                },
                SopStep {
                    number: 2,
                    title: "Mutate approved body".into(),
                    kind: SopStepKind::Capability,
                    capability: Some("mutate.forge".into()),
                    ..SopStep::default()
                },
                forge_comment_step(3),
            ],
            cooldown_secs: 0,
            max_concurrent: 1,
            location: None,
            deterministic: true,
            agent: None,
            admission_policy: SopAdmissionPolicy::Parallel,
            max_pending_approvals: 0,
            decision: None,
        }
    }

    fn same_step_revisit_forge_comment_sop(name: &str) -> Sop {
        Sop {
            name: name.into(),
            description: "checkpoint -> marker -> checkpoint -> forge".into(),
            version: "1.0.0".into(),
            priority: SopPriority::Normal,
            execution_mode: SopExecutionMode::Deterministic,
            triggers: vec![SopTrigger::Manual],
            steps: vec![
                SopStep {
                    number: 1,
                    title: "Checkpoint".into(),
                    kind: SopStepKind::Checkpoint,
                    routing: crate::sop::step_contract::StepRouting {
                        switch: vec![
                            crate::sop::step_contract::SwitchRule {
                                name: "second-visit".into(),
                                when: Some("$.steps.2.looped == true".into()),
                                goto: Some(3),
                            },
                            crate::sop::step_contract::SwitchRule {
                                name: "first-visit".into(),
                                when: None,
                                goto: Some(2),
                            },
                        ],
                        ..Default::default()
                    },
                    ..SopStep::default()
                },
                SopStep {
                    number: 2,
                    title: "Mark loop".into(),
                    kind: SopStepKind::Capability,
                    capability: Some("mutate.forge".into()),
                    routing: crate::sop::step_contract::StepRouting {
                        next: Some(1),
                        ..Default::default()
                    },
                    ..SopStep::default()
                },
                forge_comment_step(3),
            ],
            cooldown_secs: 0,
            max_concurrent: 1,
            location: None,
            deterministic: true,
            agent: None,
            admission_policy: SopAdmissionPolicy::Parallel,
            max_pending_approvals: 0,
            decision: None,
        }
    }

    struct FailFirstFinishStore {
        inner: InMemoryRunStore,
        fail_next_finish: std::sync::atomic::AtomicBool,
    }

    impl FailFirstFinishStore {
        fn new() -> Self {
            Self {
                inner: InMemoryRunStore::new(),
                fail_next_finish: std::sync::atomic::AtomicBool::new(true),
            }
        }
    }

    impl SopRunStore for FailFirstFinishStore {
        fn save_run(&self, run: &PersistedRun) -> Result<(), StoreError> {
            self.inner.save_run(run)
        }

        fn save_run_with_event(
            &self,
            run: &PersistedRun,
            event: &SopEventRecord,
        ) -> Result<u64, StoreError> {
            self.inner.save_run_with_event(run, event)
        }

        fn finish_run(&self, run_id: &str, terminal: &PersistedRun) -> Result<(), StoreError> {
            if self
                .fail_next_finish
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(StoreError::Backend(
                    "injected first terminal persistence failure".into(),
                ));
            }
            self.inner.finish_run(run_id, terminal)
        }

        fn finish_run_with_event(
            &self,
            run_id: &str,
            terminal: &PersistedRun,
            event: &SopEventRecord,
        ) -> Result<u64, StoreError> {
            if self
                .fail_next_finish
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(StoreError::Backend(
                    "injected first terminal persistence failure".into(),
                ));
            }
            self.inner.finish_run_with_event(run_id, terminal, event)
        }

        fn load_active_runs(&self) -> Result<Vec<PersistedRun>, StoreError> {
            self.inner.load_active_runs()
        }

        fn load_terminal_runs(&self, limit: usize) -> Result<Vec<PersistedRun>, StoreError> {
            self.inner.load_terminal_runs(limit)
        }

        fn load_run(&self, run_id: &str) -> Result<Option<PersistedRun>, StoreError> {
            self.inner.load_run(run_id)
        }

        fn last_terminal_completed_at(&self, sop_name: &str) -> Result<Option<String>, StoreError> {
            self.inner.last_terminal_completed_at(sop_name)
        }

        fn try_claim_run(
            &self,
            run_id: &str,
            sop_name: &str,
            per_sop_cap: usize,
            global_cap: usize,
        ) -> Result<Option<ClaimToken>, StoreError> {
            self.inner
                .try_claim_run(run_id, sop_name, per_sop_cap, global_cap)
        }

        fn renew_claim_for_restore(
            &self,
            run_id: &str,
            sop_name: &str,
        ) -> Result<ClaimToken, StoreError> {
            self.inner.renew_claim_for_restore(run_id, sop_name)
        }

        fn claim_counts(&self, sop_name: &str) -> Result<(usize, usize), StoreError> {
            self.inner.claim_counts(sop_name)
        }

        fn heartbeat_claim(&self, token: &ClaimToken) -> Result<(), StoreError> {
            self.inner.heartbeat_claim(token)
        }

        fn release_claim(&self, token: &ClaimToken) -> Result<(), StoreError> {
            self.inner.release_claim(token)
        }

        fn expired_claims(&self, now_iso: &str) -> Result<Vec<ClaimToken>, StoreError> {
            self.inner.expired_claims(now_iso)
        }

        fn append_event(&self, event: &SopEventRecord) -> Result<u64, StoreError> {
            self.inner.append_event(event)
        }

        fn list_events(&self, run_id: &str) -> Result<Vec<SopEventRecord>, StoreError> {
            self.inner.list_events(run_id)
        }

        fn save_proposal(&self, proposal: &ProposalRecord) -> Result<(), StoreError> {
            self.inner.save_proposal(proposal)
        }

        fn load_proposal(&self, id: &str) -> Result<Option<ProposalRecord>, StoreError> {
            self.inner.load_proposal(id)
        }

        fn list_proposals(
            &self,
            status: Option<ProposalStatus>,
        ) -> Result<Vec<ProposalRecord>, StoreError> {
            self.inner.list_proposals(status)
        }

        fn prune(&self, policy: &RetentionPolicy) -> Result<usize, StoreError> {
            self.inner.prune(policy)
        }

        fn health_check(&self) -> bool {
            self.inner.health_check()
        }

        fn backend(&self) -> &'static str {
            "fail-first-finish-test"
        }
    }

    #[test]
    fn intake_gate_pipeline_pipes_the_trigger_payload_through_a_step_one_checkpoint() {
        // A step-one intake gate can use `checkpoint -> capability -> ...`. The
        // step-1 checkpoint has no prior step result, so its resume must pipe
        // the TRIGGER PAYLOAD forward (mapping identical to `step_input_value`),
        // not Null — otherwise the first work step is starved of the event.
        let sop = Sop {
            name: "intake-gate".into(),
            description: "checkpoint before work".into(),
            version: "1.0.0".into(),
            priority: SopPriority::Normal,
            execution_mode: SopExecutionMode::Deterministic,
            triggers: vec![SopTrigger::Manual],
            steps: vec![
                SopStep {
                    number: 1,
                    title: "Intake gate".into(),
                    kind: SopStepKind::Checkpoint,
                    ..SopStep::default()
                },
                SopStep {
                    number: 2,
                    title: "Work".into(),
                    kind: SopStepKind::Capability,
                    capability: Some("noop".into()),
                    ..SopStep::default()
                },
            ],
            cooldown_secs: 0,
            max_concurrent: 1,
            location: None,
            deterministic: true,
            admission_policy: SopAdmissionPolicy::Parallel,
            max_pending_approvals: 0,
            agent: None,
            decision: None,
        };
        let mut engine = engine_with_sops(vec![sop]);
        let event = SopEvent {
            source: SopTriggerSource::Channel,
            topic: Some("git.main:issues.opened".into()),
            payload: Some(r#"{"repo":"o/r","number":7}"#.into()),
            timestamp: now_iso8601(),
        };
        let first = engine.start_run("intake-gate", event).unwrap();
        assert!(
            matches!(first, SopRunAction::CheckpointWait { .. }),
            "run must park at the step-1 intake gate: {first:?}"
        );
        let run_id = extract_run_id(&first).to_string();

        let outcome = engine
            .resolve_via_broker_inline(
                &run_id,
                super::super::approval::ApprovalDecision::Approve,
                super::super::approval::ApprovalPrincipal::cli(None),
            )
            .expect("intake gate approve resolves");
        assert!(
            matches!(
                outcome,
                super::super::approval::BrokerOutcome::Resolved(
                    super::super::approval::ResolveOutcome::Resumed(_)
                )
            ),
            "expected Resolved(Resumed), got {outcome:?}"
        );
        // The noop capability echoes its input: the recorded step-2 output must
        // BE the trigger payload, proving it crossed the step-1 checkpoint.
        let run = engine
            .last_finished_run("intake-gate")
            .expect("run completed");
        assert_eq!(run.status, SopRunStatus::Completed);
        let step2 = run
            .step_results
            .iter()
            .find(|r| r.step_number == 2)
            .expect("step 2 recorded");
        let parsed: serde_json::Value =
            serde_json::from_str(&step2.output).expect("step-2 output is json");
        assert_eq!(
            parsed,
            serde_json::json!({"repo": "o/r", "number": 7}),
            "the trigger payload must survive the step-1 checkpoint"
        );
    }

    #[test]
    fn forge_comment_refuses_without_prior_ledgered_checkpoint() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut engine = engine_with_sops(vec![direct_forge_comment_sop("forge-direct")])
            .with_capabilities(forge_comment_registry(Arc::clone(&calls)));

        let first = engine.start_run("forge-direct", manual_event()).unwrap();
        let run_id = extract_run_id(&first).to_string();
        let final_action = engine
            .drive_headless_deterministic(&run_id, first)
            .expect("direct forge run should fail closed");

        assert!(
            matches!(final_action, SopRunAction::Failed { .. }),
            "direct forge.comment must fail closed, got {final_action:?}"
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "forge adapter must not be called before a ledgered checkpoint"
        );
        let run = engine
            .last_finished_run("forge-direct")
            .expect("failed run should be retained");
        let result = run
            .step_results
            .iter()
            .find(|result| result.step_number == 1)
            .expect("forge step result recorded");
        assert_eq!(result.status, SopStepStatus::Failed);
        assert!(
            result.output.contains("immediately preceding checkpoint"),
            "failure should name the missing authorization invariant: {result:?}"
        );
    }

    #[test]
    fn forge_comment_runs_after_checkpoint_resolution() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut engine = engine_with_sops(vec![checkpoint_forge_comment_sop("forge-approved")])
            .with_capabilities(forge_comment_registry(Arc::clone(&calls)));

        let first = engine
            .start_run("forge-approved", forge_comment_event())
            .unwrap();
        assert!(
            matches!(first, SopRunAction::CheckpointWait { .. }),
            "forge run must park at the checkpoint before writing: {first:?}"
        );
        let run_id = extract_run_id(&first).to_string();

        let outcome = engine
            .resolve_via_broker_inline(
                &run_id,
                super::super::approval::ApprovalDecision::Approve,
                super::super::approval::ApprovalPrincipal::cli(None),
            )
            .expect("checkpoint approve resolves");
        let super::super::approval::BrokerOutcome::Resolved(
            super::super::approval::ResolveOutcome::Resumed(final_action),
        ) = outcome
        else {
            panic!("expected Resolved(Resumed), got {outcome:?}");
        };

        assert!(
            matches!(*final_action, SopRunAction::Completed { .. }),
            "approved forge tail must complete headlessly: {final_action:?}"
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "forge adapter should run exactly once after checkpoint approval"
        );
        let events = engine.run_events(&run_id).unwrap_or_default();
        assert!(
            events.iter().any(|ev| ev.kind == "gate_resolved"),
            "checkpoint resolution must append the ledger row before forge.comment executes: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|ev| ev.kind == "capability_effect_completed"),
            "forge.comment success must write a durable effect marker: {events:?}"
        );
        let run = engine
            .last_finished_run("forge-approved")
            .expect("run reached the finished list");
        assert_eq!(run.status, SopRunStatus::Completed);
    }

    #[test]
    fn forge_comment_replay_after_terminal_persist_failure_does_not_repost() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let store: Arc<dyn SopRunStore> = Arc::new(FailFirstFinishStore::new());
        let mut engine = engine_with_sops(vec![checkpoint_forge_comment_sop("forge-replay")])
            .with_store(Arc::clone(&store))
            .with_capabilities(forge_comment_registry(Arc::clone(&calls)));

        let first = engine
            .start_run("forge-replay", forge_comment_event())
            .unwrap();
        assert!(
            matches!(first, SopRunAction::CheckpointWait { .. }),
            "forge run must park before writing: {first:?}"
        );
        let run_id = extract_run_id(&first).to_string();

        let first_error = engine
            .resolve_via_broker_inline(
                &run_id,
                super::super::approval::ApprovalDecision::Approve,
                super::super::approval::ApprovalPrincipal::cli(None),
            )
            .expect_err("injected terminal persistence failure must propagate");
        assert!(
            first_error
                .to_string()
                .contains("terminal persistence failed"),
            "injected terminal persistence failure must fail closed: {first_error}"
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "first approval performs the public forge write once"
        );
        assert!(
            engine.get_run(&run_id).is_some(),
            "terminal persistence failure keeps the in-memory run active"
        );
        assert!(
            engine.last_finished_run("forge-replay").is_none(),
            "terminal persistence failure must not move the run to finished_runs"
        );
        let first_events = engine.run_events(&run_id).unwrap();
        assert_eq!(
            first_events
                .iter()
                .filter(|ev| ev.kind == "capability_effect_started")
                .count(),
            1,
            "forge write must have a durable started marker before the public send: {first_events:?}"
        );
        assert_eq!(
            first_events
                .iter()
                .filter(|ev| ev.kind == "capability_effect_completed")
                .count(),
            1,
            "forge write must have a durable completed marker after the public send: {first_events:?}"
        );

        drop(engine);

        let mut restarted = engine_with_sops(vec![checkpoint_forge_comment_sop("forge-replay")])
            .with_store(Arc::clone(&store))
            .with_capabilities(forge_comment_registry(Arc::clone(&calls)));
        restarted.restore_runs();
        assert_eq!(
            restarted.get_run(&run_id).map(|run| run.status),
            Some(SopRunStatus::Running),
            "restart restores the durable in-flight capability state"
        );

        let restored_run = restarted.get_run(&run_id).cloned().unwrap();
        let restored_sop = restarted.get_sop("forge-replay").cloned().unwrap();
        let restored_step = restored_sop
            .steps
            .iter()
            .find(|step| step.capability_id() == Some("forge.comment"))
            .cloned()
            .unwrap();
        let restored_step_number = restored_step.number;
        let replay_input = step_input_value(&restored_run, restored_step_number);
        let capability_input = restored_step.capability_call_input(replay_input.clone());
        assert!(
            restarted.forge_comment_authorized_by_prior_checkpoint(
                &restored_sop,
                &run_id,
                restored_step_number,
                &capability_input,
            ),
            "restored checkpoint authorization must still match: run={restored_run:?}, input={capability_input:?}, events={:?}",
            restarted.run_events(&run_id).unwrap()
        );
        let replay_action = restarted
            .dispatch_deterministic_step(&run_id, &restored_sop, restored_step_number, replay_input)
            .expect("restored forge step dispatches");
        let second_final_action = restarted
            .drive_headless_deterministic(&run_id, replay_action)
            .expect("restored deterministic capability resumes");
        assert!(
            matches!(second_final_action, SopRunAction::Completed { .. }),
            "replay with a completed effect marker must complete without posting again: {second_final_action:?}"
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "replay after terminal persistence failure must not create a second public comment"
        );
        let events = restarted.run_events(&run_id).unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|ev| ev.kind == "capability_effect_started")
                .count(),
            1,
            "replay must not write a second started marker: {events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|ev| ev.kind == "capability_effect_completed")
                .count(),
            1,
            "replay must reuse the completed effect marker: {events:?}"
        );
        let run = restarted
            .last_finished_run("forge-replay")
            .expect("replayed run reaches finished list");
        assert_eq!(run.status, SopRunStatus::Completed);
    }

    #[test]
    fn forge_comment_rejects_agent_resolved_checkpoint() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut engine = engine_with_sops(vec![checkpoint_forge_comment_sop("forge-agent")])
            .with_capabilities(forge_comment_registry(Arc::clone(&calls)));

        let first = engine
            .start_run("forge-agent", forge_comment_event())
            .unwrap();
        assert!(
            matches!(first, SopRunAction::CheckpointWait { .. }),
            "forge run must park at the checkpoint before writing: {first:?}"
        );
        let run_id = extract_run_id(&first).to_string();

        let outcome = engine
            .resolve_via_broker_inline(
                &run_id,
                super::super::approval::ApprovalDecision::Approve,
                super::super::approval::ApprovalPrincipal::agent("triage-agent"),
            )
            .expect("agent checkpoint approve resolves through default approval mode");
        let super::super::approval::BrokerOutcome::Resolved(
            super::super::approval::ResolveOutcome::Resumed(final_action),
        ) = outcome
        else {
            panic!("expected Resolved(Resumed), got {outcome:?}");
        };

        assert!(
            matches!(*final_action, SopRunAction::Failed { .. }),
            "agent-cleared checkpoint must not authorize forge.comment: {final_action:?}"
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "forge adapter must not run after an agent-sourced checkpoint approval"
        );
        let events = engine.run_events(&run_id).unwrap_or_default();
        assert!(
            events.iter().any(|event| {
                event.kind == "gate_resolved"
                    && event.payload.get("source").and_then(|value| value.as_str()) == Some("agent")
            }),
            "test must prove the rejected ledger row was agent-sourced: {events:?}"
        );
        let run = engine
            .last_finished_run("forge-agent")
            .expect("failed run should be retained");
        let result = run
            .step_results
            .iter()
            .find(|result| result.step_number == 2)
            .expect("forge step result recorded");
        assert_eq!(result.status, SopStepStatus::Failed);
        assert!(
            result.output.contains("immediately preceding checkpoint"),
            "failure should name the checkpoint authorization invariant: {result:?}"
        );
    }
    #[test]
    fn forge_comment_rejects_payload_mutated_after_checkpoint() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut engine = engine_with_sops(vec![checkpoint_mutates_before_forge_comment_sop(
            "forge-mutated",
        )])
        .with_capabilities(forge_comment_registry_with_mutator(Arc::clone(&calls)));

        let first = engine
            .start_run("forge-mutated", forge_comment_event())
            .unwrap();
        assert!(
            matches!(first, SopRunAction::CheckpointWait { .. }),
            "run must park at the checkpoint before any forge write: {first:?}"
        );
        let run_id = extract_run_id(&first).to_string();

        let outcome = engine
            .resolve_via_broker_inline(
                &run_id,
                super::super::approval::ApprovalDecision::Approve,
                super::super::approval::ApprovalPrincipal::cli(None),
            )
            .expect("checkpoint approve resolves");
        let super::super::approval::BrokerOutcome::Resolved(
            super::super::approval::ResolveOutcome::Resumed(final_action),
        ) = outcome
        else {
            panic!("expected Resolved(Resumed), got {outcome:?}");
        };

        assert!(
            matches!(*final_action, SopRunAction::Failed { .. }),
            "mutated forge payload must require a new checkpoint: {final_action:?}"
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "forge adapter must not run after an intervening capability changes the approved body"
        );
        let run = engine
            .last_finished_run("forge-mutated")
            .expect("failed run should be retained");
        let result = run
            .step_results
            .iter()
            .find(|result| result.step_number == 3)
            .expect("forge step result recorded");
        assert_eq!(result.status, SopStepStatus::Failed);
        assert!(
            result
                .output
                .contains("exact repo, number, body, and channel"),
            "failure should name the exact payload invariant: {result:?}"
        );
    }

    #[test]
    fn forge_comment_rejects_channel_changed_after_checkpoint() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut engine = engine_with_sops(vec![checkpoint_forge_comment_sop_with_channel(
            "forge-channel-mismatch",
            "git.admin",
        )])
        .with_capabilities(forge_comment_registry(Arc::clone(&calls)));

        let first = engine
            .start_run("forge-channel-mismatch", forge_comment_event())
            .unwrap();
        assert!(
            matches!(first, SopRunAction::CheckpointWait { .. }),
            "run must park at the checkpoint before any forge write: {first:?}"
        );
        let run_id = extract_run_id(&first).to_string();

        let outcome = engine
            .resolve_via_broker_inline(
                &run_id,
                super::super::approval::ApprovalDecision::Approve,
                super::super::approval::ApprovalPrincipal::cli(None),
            )
            .expect("checkpoint approve resolves");
        let super::super::approval::BrokerOutcome::Resolved(
            super::super::approval::ResolveOutcome::Resumed(final_action),
        ) = outcome
        else {
            panic!("expected Resolved(Resumed), got {outcome:?}");
        };

        assert!(
            matches!(*final_action, SopRunAction::Failed { .. }),
            "changed forge channel must require a new checkpoint: {final_action:?}"
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "forge adapter must not run when the approved channel differs from the static forge target"
        );
        let run = engine
            .last_finished_run("forge-channel-mismatch")
            .expect("failed run should be retained");
        let result = run
            .step_results
            .iter()
            .find(|result| result.step_number == 2)
            .expect("forge step result recorded");
        assert_eq!(result.status, SopStepStatus::Failed);
        assert!(
            result
                .output
                .contains("exact repo, number, body, and channel"),
            "failure should name the exact target invariant: {result:?}"
        );
    }

    #[test]
    fn forge_comment_rejects_stale_ledger_from_prior_checkpoint() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut engine =
            engine_with_sops(vec![two_checkpoint_forge_comment_sop("forge-stale-ledger")])
                .with_capabilities(forge_comment_registry(Arc::clone(&calls)));

        let first = engine
            .start_run("forge-stale-ledger", forge_comment_event())
            .unwrap();
        assert!(
            matches!(first, SopRunAction::CheckpointWait { .. }),
            "run must park at the first checkpoint: {first:?}"
        );
        let run_id = extract_run_id(&first).to_string();

        let first_outcome = engine
            .resolve_via_broker_inline(
                &run_id,
                super::super::approval::ApprovalDecision::Approve,
                super::super::approval::ApprovalPrincipal::cli(None),
            )
            .expect("first checkpoint approve resolves");
        let super::super::approval::BrokerOutcome::Resolved(
            super::super::approval::ResolveOutcome::Resumed(parked_at_second),
        ) = first_outcome
        else {
            panic!("expected first checkpoint to resume into second gate, got {first_outcome:?}");
        };
        assert!(
            matches!(*parked_at_second, SopRunAction::CheckpointWait { .. }),
            "first approval should drive the noop bridge and park at checkpoint 3: {parked_at_second:?}"
        );

        let final_action = engine
            .decide_checkpoint(&run_id, super::super::approval::ApprovalDecision::Approve)
            .expect("direct second checkpoint approval should resume into guarded forge step");
        assert!(
            matches!(final_action, SopRunAction::Failed { .. }),
            "unaudited second checkpoint must fail before forge.comment, got {final_action:?}"
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "stale checkpoint-1 ledger row must not authorize checkpoint-3 forge write"
        );
        let events = engine.run_events(&run_id).unwrap_or_default();
        assert!(
            events.iter().any(|event| {
                event.kind == "gate_resolved"
                    && event.payload.get("step").and_then(|value| value.as_u64()) == Some(1)
            }),
            "first checkpoint must write the audited ledger row: {events:?}"
        );
        assert!(
            !events.iter().any(|event| {
                event.kind == "gate_resolved"
                    && event.payload.get("step").and_then(|value| value.as_u64()) == Some(3)
            }),
            "direct checkpoint approval must not synthesize a ledger row for step 3: {events:?}"
        );
        let run = engine
            .last_finished_run("forge-stale-ledger")
            .expect("failed run should be retained");
        let result = run
            .step_results
            .iter()
            .find(|result| result.step_number == 4)
            .expect("forge step result recorded");
        assert_eq!(result.status, SopStepStatus::Failed);
        assert!(
            result.output.contains("immediately preceding checkpoint"),
            "failure should name the missing checkpoint-specific ledger row: {result:?}"
        );
    }

    #[test]
    fn forge_comment_rejects_stale_ledger_from_prior_visit_of_same_checkpoint() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut engine = engine_with_sops(vec![same_step_revisit_forge_comment_sop(
            "forge-same-step-revisit",
        )])
        .with_capabilities(forge_comment_registry_with_mutator(Arc::clone(&calls)));

        let first = engine
            .start_run("forge-same-step-revisit", forge_comment_event())
            .unwrap();
        assert!(
            matches!(first, SopRunAction::CheckpointWait { .. }),
            "run must park at the first checkpoint visit: {first:?}"
        );
        let run_id = extract_run_id(&first).to_string();
        assert_eq!(
            engine.get_run(&run_id).map(|run| run.revision),
            Some(0),
            "first checkpoint presentation starts at revision 0"
        );

        let first_outcome = engine
            .resolve_via_broker_inline(
                &run_id,
                super::super::approval::ApprovalDecision::Approve,
                super::super::approval::ApprovalPrincipal::cli(None),
            )
            .expect("first checkpoint approve resolves");
        let super::super::approval::BrokerOutcome::Resolved(
            super::super::approval::ResolveOutcome::Resumed(second_visit),
        ) = first_outcome
        else {
            panic!("expected first checkpoint to resume into second visit, got {first_outcome:?}");
        };
        assert!(
            matches!(*second_visit, SopRunAction::CheckpointWait { .. }),
            "first approval should loop back and park at checkpoint step 1 again: {second_visit:?}"
        );
        assert_eq!(
            engine.get_run(&run_id).map(|run| run.revision),
            Some(1),
            "same-step checkpoint revisit must carry a fresh revision"
        );

        let final_action = engine
            .decide_checkpoint(&run_id, super::super::approval::ApprovalDecision::Approve)
            .expect("direct second checkpoint approval should resume into guarded forge step");
        assert!(
            matches!(final_action, SopRunAction::Failed { .. }),
            "direct second visit approval must not reuse the revision-0 ledger row: {final_action:?}"
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "stale first-visit ledger row must not authorize the second-visit forge write"
        );

        let events = engine.run_events(&run_id).unwrap_or_default();
        assert!(
            events.iter().any(|event| {
                event.kind == "gate_resolved"
                    && event.payload.get("step").and_then(|value| value.as_u64()) == Some(1)
                    && event
                        .payload
                        .get("checkpoint_revision")
                        .and_then(|value| value.as_u64())
                        == Some(0)
            }),
            "first visit must write the revision-0 ledger row: {events:?}"
        );
        assert!(
            !events.iter().any(|event| {
                event.kind == "gate_resolved"
                    && event.payload.get("step").and_then(|value| value.as_u64()) == Some(1)
                    && event
                        .payload
                        .get("checkpoint_revision")
                        .and_then(|value| value.as_u64())
                        == Some(1)
            }),
            "direct second visit approval must not synthesize a revision-1 ledger row: {events:?}"
        );
        let run = engine
            .last_finished_run("forge-same-step-revisit")
            .expect("failed run should be retained");
        let result = run
            .step_results
            .iter()
            .find(|result| result.step_number == 3)
            .expect("forge step result recorded");
        assert_eq!(result.status, SopStepStatus::Failed);
        assert!(
            result.output.contains("immediately preceding checkpoint"),
            "failure should name the checkpoint authorization invariant: {result:?}"
        );
    }

    #[test]
    fn resolve_via_broker_approves_checkpoint_and_drives_capability_tail() {
        // The checkpoint bridge (B3): an out-of-band approve of a PausedCheckpoint
        // through the chokepoint must (a) write the audit ledger row, (b) resume via
        // approve_step, and (c) DRIVE the post-checkpoint capability steps
        // headlessly to completion - no live agent turn involved.
        let mut engine = engine_with_sops(vec![capability_checkpoint_sop("cp-tail")]);
        let first = engine.start_run("cp-tail", manual_event()).unwrap();
        let run_id = extract_run_id(&first).to_string();
        let parked = engine
            .drive_headless_deterministic(&run_id, first)
            .expect("drive to the checkpoint");
        assert!(
            matches!(parked, SopRunAction::CheckpointWait { .. }),
            "run must park at the step-2 checkpoint: {parked:?}"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint
        );

        let outcome = engine
            .resolve_via_broker_inline(
                &run_id,
                super::super::approval::ApprovalDecision::Approve,
                super::super::approval::ApprovalPrincipal::cli(None),
            )
            .expect("checkpoint approve resolves");
        let super::super::approval::BrokerOutcome::Resolved(
            super::super::approval::ResolveOutcome::Resumed(final_action),
        ) = outcome
        else {
            panic!("expected Resolved(Resumed), got {outcome:?}");
        };
        assert!(
            matches!(*final_action, SopRunAction::Completed { .. }),
            "the capability tail must run to completion headlessly: {final_action:?}"
        );
        let run = engine
            .last_finished_run("cp-tail")
            .expect("run reached the finished list");
        assert_eq!(run.status, SopRunStatus::Completed);
        assert_eq!(
            run.step_results.len(),
            3,
            "all three steps (cap, checkpoint, cap) recorded results"
        );
        // The resolution is ledger-audited like any approval gate.
        let events = engine.run_events(&run_id).unwrap_or_default();
        assert!(
            events.iter().any(|ev| ev.kind == "gate_resolved"),
            "checkpoint resolution must append a gate_resolved ledger row: {events:?}"
        );
    }

    #[test]
    fn deferred_checkpoint_resume_allows_cancel_before_next_capability() {
        let mut engine = engine_with_sops(vec![capability_checkpoint_sop("cp-deferred")]);
        let first = engine.start_run("cp-deferred", manual_event()).unwrap();
        let run_id = extract_run_id(&first).to_string();
        let parked = engine
            .drive_headless_deterministic(&run_id, first)
            .expect("drive to checkpoint");
        assert!(matches!(parked, SopRunAction::CheckpointWait { .. }));

        let outcome = engine
            .resolve_via_broker_deferred(
                &run_id,
                super::super::approval::ApprovalDecision::Approve,
                super::super::approval::ApprovalPrincipal::cli(None),
            )
            .expect("deferred checkpoint approve resolves");
        let super::super::approval::BrokerOutcome::Resolved(
            super::super::approval::ResolveOutcome::Resumed(action),
        ) = outcome
        else {
            panic!("expected Resolved(Resumed), got {outcome:?}");
        };
        assert!(
            matches!(*action, SopRunAction::DeterministicStep { ref step, .. } if step.number == 3),
            "the gateway path must return the next capability without executing it: {action:?}"
        );

        assert_eq!(
            engine
                .cancel_run_idempotent(&run_id, None, Some("gateway:operator".into()))
                .unwrap(),
            Some(CancelOutcome::Requested)
        );
        let terminal = engine
            .advance_headless_deterministic_step(&run_id, *action)
            .expect("the shared executor should observe cancellation first");
        assert!(matches!(terminal, SopRunAction::Cancelled { .. }));
        let run = engine
            .last_finished_run("cp-deferred")
            .expect("cancelled run retained");
        assert_eq!(run.status, SopRunStatus::Cancelled);
        assert!(
            run.step_results
                .iter()
                .all(|result| result.step_number != 3),
            "the post-checkpoint capability must not dispatch after cancellation"
        );
    }

    #[test]
    fn deterministic_start_pipes_the_trigger_payload_into_step_one() {
        // Regression: `start_deterministic_run` hardcoded step 1's input to Null,
        // so a channel-triggered pipeline's first step never saw the event that
        // triggered it (a triage step received `null` instead of the issue). The
        // start path must apply the same step-1 = trigger-payload mapping as
        // `step_input_value` on the resume/retry paths.
        // `deterministic_sop` has an Execute-kind step 1, whose start action
        // carries the input (a capability step 1 would execute inline instead).
        let mut engine = engine_with_sops(vec![deterministic_sop("det-payload")]);
        let event = SopEvent {
            source: SopTriggerSource::Channel,
            topic: Some("git.main:issues.opened".into()),
            payload: Some(r#"{"repo":"o/r","number":12}"#.into()),
            timestamp: now_iso8601(),
        };
        let first = engine.start_run("det-payload", event).unwrap();
        match &first {
            SopRunAction::DeterministicStep { step, input, .. } => {
                assert_eq!(step.number, 1);
                assert_eq!(
                    input,
                    &serde_json::json!({"repo": "o/r", "number": 12}),
                    "step 1 must receive the parsed trigger payload, not Null"
                );
            }
            other => panic!("expected the step-1 DeterministicStep, got {other:?}"),
        }
    }

    #[test]
    fn resolve_via_broker_denies_checkpoint_through_failure_route() {
        // Deny of a parked checkpoint through the chokepoint follows the authored
        // failure route, records the reason, and audits the resolution. With the
        // default failure route, the run terminates as Failed. Previously a
        // checkpoint could not be denied out-of-band at all (the surfaces returned
        // not_waiting).
        let mut engine = engine_with_sops(vec![capability_checkpoint_sop("cp-deny")]);
        let first = engine.start_run("cp-deny", manual_event()).unwrap();
        let run_id = extract_run_id(&first).to_string();
        let parked = engine
            .drive_headless_deterministic(&run_id, first)
            .expect("drive to the checkpoint");
        assert!(matches!(parked, SopRunAction::CheckpointWait { .. }));

        let outcome = engine
            .resolve_via_broker(
                &run_id,
                super::super::approval::ApprovalDecision::Deny {
                    reason: Some("not appropriate".into()),
                },
                super::super::approval::ApprovalPrincipal::cli(None),
            )
            .expect("checkpoint deny resolves");
        assert!(
            matches!(
                outcome,
                super::super::approval::BrokerOutcome::Resolved(
                    super::super::approval::ResolveOutcome::Resumed(_)
                )
            ),
            "expected Resolved(Resumed), got {outcome:?}"
        );
        let run = engine
            .last_finished_run("cp-deny")
            .expect("denied run reached the finished list");
        assert_eq!(run.status, SopRunStatus::Failed);
        let failure_reason = run
            .failure_reason
            .as_deref()
            .expect("a denied checkpoint must retain its terminal reason");
        assert!(failure_reason.contains("not appropriate"));
        let events = engine.run_events(&run_id).unwrap_or_default();
        assert!(
            events.iter().any(|ev| ev.kind == "gate_resolved"),
            "checkpoint deny must append a gate_resolved ledger row: {events:?}"
        );
        let failure_event = events
            .iter()
            .find(|event| event.kind == "run_failed")
            .expect("checkpoint denial must append a terminal failure row");
        assert_eq!(failure_event.reason.as_deref(), Some(failure_reason));
    }

    /// `capability(noop) -> checkpoint(edit: body) -> capability(noop)`: the
    /// operator-amendable review-gate shape.
    fn editable_checkpoint_sop(name: &str) -> Sop {
        let mut sop = capability_checkpoint_sop(name);
        sop.steps[1].edit = Some("body".into());
        sop
    }

    fn payload_event(payload: &str) -> SopEvent {
        SopEvent {
            source: SopTriggerSource::Manual,
            topic: None,
            payload: Some(payload.into()),
            timestamp: now_iso8601(),
        }
    }

    #[test]
    fn resolve_via_broker_amends_checkpoint_and_pipes_the_edited_field() {
        // An Amend IS an approval of the operator's text: the edited field must
        // replace its counterpart in the piped value, become the checkpoint's
        // recorded output, and flow into the post-checkpoint capability tail —
        // while the predecessor step keeps the model's original for audit.
        let mut engine = engine_with_sops(vec![editable_checkpoint_sop("cp-amend")]);
        let first = engine
            .start_run(
                "cp-amend",
                payload_event(r#"{"body":"model draft","repo":"o/r"}"#),
            )
            .unwrap();
        let run_id = extract_run_id(&first).to_string();
        let parked = engine
            .drive_headless_deterministic(&run_id, first)
            .expect("drive to the checkpoint");
        assert!(matches!(parked, SopRunAction::CheckpointWait { .. }));

        let outcome = engine
            .resolve_via_broker_inline(
                &run_id,
                super::super::approval::ApprovalDecision::Amend {
                    text: "the operator rewrite".into(),
                },
                super::super::approval::ApprovalPrincipal::cli(None),
            )
            .expect("checkpoint amend resolves");
        assert!(
            matches!(
                outcome,
                super::super::approval::BrokerOutcome::Resolved(
                    super::super::approval::ResolveOutcome::Resumed(_)
                )
            ),
            "expected Resolved(Resumed), got {outcome:?}"
        );
        let run = engine
            .last_finished_run("cp-amend")
            .expect("amended run completed");
        assert_eq!(run.status, SopRunStatus::Completed);
        // Step 1 keeps the model's original.
        let step1: serde_json::Value = serde_json::from_str(
            &run.step_results
                .iter()
                .find(|r| r.step_number == 1)
                .unwrap()
                .output,
        )
        .unwrap();
        assert_eq!(step1["body"], "model draft");
        // The checkpoint's output AND the tail step's input carry the rewrite,
        // with the untouched fields intact.
        for step_number in [2u32, 3] {
            let out: serde_json::Value = serde_json::from_str(
                &run.step_results
                    .iter()
                    .find(|r| r.step_number == step_number)
                    .unwrap()
                    .output,
            )
            .unwrap();
            assert_eq!(
                out["body"], "the operator rewrite",
                "step {step_number} must carry the amended body"
            );
            assert_eq!(out["repo"], "o/r", "unedited fields must survive");
        }
        // The ledger records the resolution as an amend.
        let events = engine.run_events(&run_id).unwrap_or_default();
        assert!(
            events
                .iter()
                .any(|ev| ev.kind == "gate_resolved" && ev.payload["decision"] == "amend"),
            "amend must append a decision=amend ledger row: {events:?}"
        );
    }

    #[test]
    fn amend_without_a_declared_edit_field_fails_closed() {
        // No `- edit:` on the checkpoint → an Amend must be refused BEFORE any
        // ledger row or run mutation, leaving the gate parked and answerable.
        let mut engine = engine_with_sops(vec![capability_checkpoint_sop("cp-noedit")]);
        let first = engine.start_run("cp-noedit", manual_event()).unwrap();
        let run_id = extract_run_id(&first).to_string();
        let _ = engine.drive_headless_deterministic(&run_id, first).unwrap();

        let res = engine.resolve_via_broker(
            &run_id,
            super::super::approval::ApprovalDecision::Amend { text: "x".into() },
            super::super::approval::ApprovalPrincipal::cli(None),
        );
        assert!(res.is_err(), "amend without `- edit:` must fail closed");
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint,
            "the gate must stay parked"
        );
        let events = engine.run_events(&run_id).unwrap_or_default();
        assert!(
            events.iter().all(|ev| ev.kind != "gate_resolved"),
            "a refused amend must not leave a gate_resolved row: {events:?}"
        );
    }

    /// A stub `llm.generate` that bakes the reviewer feedback into its output,
    /// so a revise's re-draft is distinguishable from the original.
    struct StubLlmGenerate;

    impl super::super::capability::SopCapability for StubLlmGenerate {
        fn id(&self) -> &'static str {
            "llm.generate"
        }
        fn describe(&self) -> super::super::capability::CapabilityInfo {
            super::super::capability::CapabilityInfo {
                id: self.id(),
                description: "stub llm.generate",
                deterministic: true,
                idempotent: false,
                reversible: true,
                supports_retry: true,
                required_permissions: vec![],
                input_schema: None,
                output_schema: None,
            }
        }
        fn execute(
            &self,
            _ctx: super::super::capability::CapabilityContext,
            input: serde_json::Value,
        ) -> Result<super::super::capability::CapabilityResult> {
            let feedback = input
                .get("revision_feedback")
                .and_then(|v| v.as_str())
                .unwrap_or("none");
            Ok(super::super::capability::CapabilityResult::success(
                serde_json::json!({"body": format!("draft [feedback: {feedback}]")}),
            ))
        }
    }

    /// A stub `llm.generate` that succeeds on the FIRST draft (no
    /// `revision_feedback`) but fails on the RE-draft — so the run reaches the
    /// checkpoint normally, and only the Revise re-run models a provider outage.
    struct FailsOnlyOnRevise;

    impl super::super::capability::SopCapability for FailsOnlyOnRevise {
        fn id(&self) -> &'static str {
            "llm.generate"
        }
        fn describe(&self) -> super::super::capability::CapabilityInfo {
            super::super::capability::CapabilityInfo {
                id: self.id(),
                description: "stub llm.generate that fails only on re-draft",
                deterministic: true,
                idempotent: false,
                reversible: true,
                supports_retry: true,
                required_permissions: vec![],
                input_schema: None,
                output_schema: None,
            }
        }
        fn execute(
            &self,
            _ctx: super::super::capability::CapabilityContext,
            input: serde_json::Value,
        ) -> Result<super::super::capability::CapabilityResult> {
            if input.get("revision_feedback").is_some() {
                Ok(super::super::capability::CapabilityResult::failure(
                    "model provider unavailable",
                ))
            } else {
                Ok(super::super::capability::CapabilityResult::success(
                    serde_json::json!({"body": "original draft"}),
                ))
            }
        }
    }

    /// `capability(llm.generate stub) -> checkpoint`: the revisable review-gate
    /// shape, with the stub registered over the fail-closed builtin.
    fn revisable_checkpoint_engine(name: &str) -> SopEngine {
        let mut sop = capability_checkpoint_sop(name);
        sop.steps[0].capability = Some("llm.generate".into());
        sop.steps.truncate(2);
        let mut registry = super::super::capability::SopCapabilityRegistry::with_builtins();
        registry.register(StubLlmGenerate);
        engine_with_sops(vec![sop]).with_capabilities(Arc::new(registry))
    }

    #[test]
    fn failed_revise_writes_no_resolved_row_and_leaves_the_draft_unchanged() {
        // The resolved ledger row must not be appended before the re-draft's
        // fallible model call. A failed Revise leaves zero gate_resolved rows, the
        // original draft parked, and the revision counter untouched.
        let mut sop = capability_checkpoint_sop("cp-revise-fail");
        sop.steps[0].capability = Some("llm.generate".into());
        sop.steps.truncate(2);
        let mut registry = super::super::capability::SopCapabilityRegistry::with_builtins();
        registry.register(FailsOnlyOnRevise);
        let mut engine = engine_with_sops(vec![sop]).with_capabilities(Arc::new(registry));

        let first = engine.start_run("cp-revise-fail", manual_event()).unwrap();
        let run_id = extract_run_id(&first).to_string();
        let _ = engine.drive_headless_deterministic(&run_id, first).unwrap();
        let original_draft = engine
            .get_run(&run_id)
            .unwrap()
            .step_results
            .iter()
            .find(|r| r.step_number == 1)
            .unwrap()
            .output
            .clone();

        let res = engine.resolve_via_broker(
            &run_id,
            super::super::approval::ApprovalDecision::Revise {
                guidance: "make it shorter".into(),
            },
            super::super::approval::ApprovalPrincipal::cli(None),
        );
        assert!(res.is_err(), "a failed re-draft must surface an error");

        let run = engine.get_run(&run_id).expect("run stays parked");
        assert_eq!(run.status, SopRunStatus::PausedCheckpoint);
        assert_eq!(
            run.revision, 0,
            "a failed revise must not bump the revision"
        );
        assert_eq!(
            run.step_results
                .iter()
                .find(|r| r.step_number == 1)
                .unwrap()
                .output,
            original_draft,
            "the original draft must remain untouched"
        );
        let events = engine.run_events(&run_id).unwrap_or_default();
        assert!(
            events.iter().all(|ev| ev.kind != "gate_resolved"),
            "a failed revise must leave NO gate_resolved ledger row: {events:?}"
        );

        // The gate is still answerable: the run must admit a fresh exec claim
        // (a leaked claim from the failed revise would block this deny).
        engine
            .resolve_via_broker(
                &run_id,
                super::super::approval::ApprovalDecision::Deny { reason: None },
                super::super::approval::ApprovalPrincipal::cli(None),
            )
            .expect("the gate is still resolvable after a failed revise");
        assert_eq!(
            engine.last_finished_run("cp-revise-fail").unwrap().status,
            SopRunStatus::Failed
        );
    }

    #[test]
    fn resolve_via_broker_revises_checkpoint_and_represents_the_gate() {
        let mut engine = revisable_checkpoint_engine("cp-revise");
        let first = engine.start_run("cp-revise", manual_event()).unwrap();
        let run_id = extract_run_id(&first).to_string();
        let parked = engine
            .drive_headless_deterministic(&run_id, first)
            .expect("drive to the checkpoint");
        assert!(matches!(parked, SopRunAction::CheckpointWait { .. }));

        let outcome = engine
            .resolve_via_broker(
                &run_id,
                super::super::approval::ApprovalDecision::Revise {
                    guidance: "make it shorter".into(),
                },
                super::super::approval::ApprovalPrincipal::cli(None),
            )
            .expect("checkpoint revise resolves");
        assert!(
            matches!(
                outcome,
                super::super::approval::BrokerOutcome::Resolved(
                    super::super::approval::ResolveOutcome::Revised
                )
            ),
            "expected Resolved(Revised), got {outcome:?}"
        );
        // The run never left the gate; the draft was replaced and the gate
        // revision bumped so the old prompt's reference is superseded.
        let run = engine.get_run(&run_id).expect("run still active");
        assert_eq!(run.status, SopRunStatus::PausedCheckpoint);
        assert_eq!(run.revision, 1);
        let redraft = &run
            .step_results
            .iter()
            .find(|r| r.step_number == 1)
            .unwrap()
            .output;
        assert!(
            redraft.contains("make it shorter"),
            "the re-draft must reflect the guidance: {redraft}"
        );
        let events = engine.run_events(&run_id).unwrap_or_default();
        assert!(
            events
                .iter()
                .any(|ev| ev.kind == "gate_resolved" && ev.payload["decision"] == "revise"),
            "revise must append a decision=revise ledger row: {events:?}"
        );

        // The revised gate is still answerable: approve completes with the NEW
        // draft as the checkpoint's output.
        let outcome = engine
            .resolve_via_broker(
                &run_id,
                super::super::approval::ApprovalDecision::Approve,
                super::super::approval::ApprovalPrincipal::cli(None),
            )
            .expect("revised gate approves");
        assert!(matches!(
            outcome,
            super::super::approval::BrokerOutcome::Resolved(
                super::super::approval::ResolveOutcome::Resumed(_)
            )
        ));
        let finished = engine.last_finished_run("cp-revise").unwrap();
        assert_eq!(finished.status, SopRunStatus::Completed);
    }

    #[test]
    fn revise_is_capped_and_refuses_on_a_non_llm_predecessor() {
        // Cap: MAX_GATE_REVISIONS re-drafts, then fail closed (bounded spend).
        let mut engine = revisable_checkpoint_engine("cp-revise-cap");
        let first = engine.start_run("cp-revise-cap", manual_event()).unwrap();
        let run_id = extract_run_id(&first).to_string();
        let _ = engine.drive_headless_deterministic(&run_id, first).unwrap();
        for i in 1..=MAX_GATE_REVISIONS {
            engine
                .resolve_via_broker(
                    &run_id,
                    super::super::approval::ApprovalDecision::Revise {
                        guidance: format!("round {i}"),
                    },
                    super::super::approval::ApprovalPrincipal::cli(None),
                )
                .unwrap_or_else(|e| panic!("revision {i} within the cap must resolve: {e}"));
        }
        let res = engine.resolve_via_broker(
            &run_id,
            super::super::approval::ApprovalDecision::Revise {
                guidance: "one too many".into(),
            },
            super::super::approval::ApprovalPrincipal::cli(None),
        );
        assert!(
            res.is_err(),
            "the revision cap must refuse further re-drafts"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().revision,
            MAX_GATE_REVISIONS
        );

        // A noop predecessor is not revisable at all (nothing to re-draft).
        let mut engine = engine_with_sops(vec![capability_checkpoint_sop("cp-norevise")]);
        let first = engine.start_run("cp-norevise", manual_event()).unwrap();
        let run_id = extract_run_id(&first).to_string();
        let _ = engine.drive_headless_deterministic(&run_id, first).unwrap();
        let res = engine.resolve_via_broker(
            &run_id,
            super::super::approval::ApprovalDecision::Revise {
                guidance: "shorter".into(),
            },
            super::super::approval::ApprovalPrincipal::cli(None),
        );
        assert!(
            res.is_err(),
            "a gate without an llm.generate predecessor must refuse revise"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint
        );
    }

    #[test]
    fn gate_presentations_get_unique_revisions_and_a_per_gate_revise_budget() {
        // llm -> checkpoint -> llm -> checkpoint. Every gate presentation the
        // run ever makes must carry a UNIQUE revision (so a stale earlier-gate
        // prompt can never resolve a later gate), and the revise cap must be a
        // per-GATE budget, not a run-wide one.
        let mut sop = capability_checkpoint_sop("cp-two-gates");
        sop.steps[0].capability = Some("llm.generate".into());
        sop.steps[2].capability = Some("llm.generate".into());
        sop.steps.push(SopStep {
            number: 4,
            title: "Gate 2".into(),
            kind: SopStepKind::Checkpoint,
            ..SopStep::default()
        });
        let mut registry = super::super::capability::SopCapabilityRegistry::with_builtins();
        registry.register(StubLlmGenerate);
        let mut engine = engine_with_sops(vec![sop]).with_capabilities(Arc::new(registry));

        let first = engine.start_run("cp-two-gates", manual_event()).unwrap();
        let run_id = extract_run_id(&first).to_string();
        let _ = engine.drive_headless_deterministic(&run_id, first).unwrap();
        {
            let run = engine.get_run(&run_id).unwrap();
            assert_eq!(run.current_step, 2, "parked at gate 1");
            assert_eq!(run.revision, 0, "the run's first gate is revision 0");
            assert_eq!(run.revision_base, 0);
        }
        // One revise at gate 1: revision 1.
        engine
            .resolve_via_broker_inline(
                &run_id,
                super::super::approval::ApprovalDecision::Revise {
                    guidance: "shorter".into(),
                },
                super::super::approval::ApprovalPrincipal::cli(None),
            )
            .unwrap();
        assert_eq!(engine.get_run(&run_id).unwrap().revision, 1);
        // Approve gate 1 -> the tail drives to gate 2, whose presentation must
        // be revision 2 (unique vs gate 1's 0 and 1) with a FRESH revise budget.
        engine
            .resolve_via_broker_inline(
                &run_id,
                super::super::approval::ApprovalDecision::Approve,
                super::super::approval::ApprovalPrincipal::cli(None),
            )
            .unwrap();
        {
            let run = engine.get_run(&run_id).unwrap();
            assert_eq!(run.status, SopRunStatus::PausedCheckpoint);
            assert_eq!(run.current_step, 4, "parked at gate 2");
            assert_eq!(
                run.revision, 2,
                "a new gate presentation bumps past every earlier reference"
            );
            assert_eq!(run.revision_base, 2, "the revise budget rebases per gate");
        }
        // Gate 2 has its FULL budget despite gate 1's spend.
        for i in 1..=MAX_GATE_REVISIONS {
            engine
                .resolve_via_broker_inline(
                    &run_id,
                    super::super::approval::ApprovalDecision::Revise {
                        guidance: format!("gate2 round {i}"),
                    },
                    super::super::approval::ApprovalPrincipal::cli(None),
                )
                .unwrap_or_else(|e| panic!("gate 2 revision {i} within its own budget: {e}"));
        }
        assert!(
            engine
                .resolve_via_broker_inline(
                    &run_id,
                    super::super::approval::ApprovalDecision::Revise {
                        guidance: "over budget".into(),
                    },
                    super::super::approval::ApprovalPrincipal::cli(None),
                )
                .is_err(),
            "gate 2's own cap must still bound spend"
        );
    }

    #[test]
    fn terminal_run_removes_the_park_snapshot_file() {
        // Fix 0b: a resolved run must not leave a stale `<run_id>.state.json`
        // claiming it is still paused — the run store and approval ledger are
        // the durable record, the snapshot is only a rehydration artifact.
        let dir = std::env::temp_dir().join(format!("zc-snapshot-cleanup-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut sop = capability_checkpoint_sop("cp-snapshot");
        sop.location = Some(dir.clone());
        let mut engine = engine_with_sops(vec![sop]);

        // Denied run: snapshot written at park, gone after the deny.
        let first = engine.start_run("cp-snapshot", manual_event()).unwrap();
        let run_id = extract_run_id(&first).to_string();
        let _ = engine.drive_headless_deterministic(&run_id, first).unwrap();
        let state_file = dir.join(format!("{run_id}.state.json"));
        assert!(state_file.exists(), "the park must write the snapshot");
        engine
            .resolve_via_broker_inline(
                &run_id,
                super::super::approval::ApprovalDecision::Deny { reason: None },
                super::super::approval::ApprovalPrincipal::cli(None),
            )
            .unwrap();
        assert!(
            !state_file.exists(),
            "a terminally denied run must remove its park snapshot"
        );

        // Approved run: snapshot gone after completion too.
        let first = engine.start_run("cp-snapshot", manual_event()).unwrap();
        let run_id = extract_run_id(&first).to_string();
        let _ = engine.drive_headless_deterministic(&run_id, first).unwrap();
        let state_file = dir.join(format!("{run_id}.state.json"));
        assert!(state_file.exists());
        engine
            .resolve_via_broker_inline(
                &run_id,
                super::super::approval::ApprovalDecision::Approve,
                super::super::approval::ApprovalPrincipal::cli(None),
            )
            .unwrap();
        assert!(
            !state_file.exists(),
            "a completed run must remove its park snapshot"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sop_approve_tool_resumes_deterministic_checkpoint() {
        // Regression guard: the sop_approve tool must route a
        // PausedCheckpoint to approve_step, because resolve_gate reports NotWaiting
        // for it. Without that routing the tool answers "not waiting for approval"
        // and a deterministic run is stuck unresumable through every surface.
        use crate::tools::SopApproveTool;
        use zeroclaw_api::tool::Tool;

        let mut engine = engine_with_sops(vec![deterministic_sop("det-cp")]);
        let action = engine.start_run("det-cp", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        let action = engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1-out"), None)
            .unwrap();
        assert!(matches!(action, SopRunAction::CheckpointWait { .. }));
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint
        );

        let tool = SopApproveTool::new(std::sync::Arc::new(std::sync::Mutex::new(engine)));
        let result = tool
            .execute(serde_json::json!({ "run_id": run_id }))
            .await
            .unwrap();
        assert!(
            result.success,
            "sop_approve must resume a deterministic checkpoint, not report not-waiting: {result:?}"
        );
        assert!(
            result.output.contains("Approved"),
            "checkpoint resume should be reported as approved: {result:?}"
        );
    }

    #[test]
    fn engine_restores_runs_from_store() {
        use super::super::store::SqliteRunStore;
        let path =
            std::env::temp_dir().join(format!("zc-sop-engine-restore-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        // Seed a WaitingApproval run directly into a durable store.
        let store = std::sync::Arc::new(SqliteRunStore::open(&path).unwrap());
        let run = SopRun {
            run_id: "r-restore".to_string(),
            sop_name: "deploy".to_string(),
            initiating_agent: None,
            memory_owner: None,
            trigger_event: SopEvent {
                source: SopTriggerSource::Manual,
                topic: None,
                payload: None,
                timestamp: now_iso8601(),
            },
            frame_marker_id: "marker-restore".to_string(),
            status: SopRunStatus::WaitingApproval,
            current_step: 1,
            total_steps: 2,
            started_at: now_iso8601(),
            completed_at: None,
            failure_reason: None,
            step_results: Vec::new(),
            waiting_since: Some(now_iso8601()),
            llm_calls_saved: 0,
            revision: 0,
            revision_base: 0,
            decided_mode: None,
            decisions: std::collections::BTreeMap::new(),
        };
        store
            .save_run(&PersistedRun::new(
                run,
                now_iso8601(),
                SopTriggerSource::Manual,
            ))
            .unwrap();
        // A fresh engine wired to the same store rehydrates the run on boot.
        let mut engine = SopEngine::new(SopConfig::default()).with_store(store);
        engine.restore_runs();
        assert!(engine.active_runs().contains_key("r-restore"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn engine_persist_bumps_revision_across_active_and_terminal() {
        use super::super::store::SqliteRunStore;
        let path =
            std::env::temp_dir().join(format!("zc-sop-engine-persist-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = std::sync::Arc::new(SqliteRunStore::open(&path).unwrap());
        let mut engine = SopEngine::new(SopConfig::default()).with_store(store.clone());

        let mut run = SopRun {
            run_id: "r-persist".to_string(),
            sop_name: "deploy".to_string(),
            initiating_agent: None,
            memory_owner: None,
            trigger_event: SopEvent {
                source: SopTriggerSource::Manual,
                topic: None,
                payload: None,
                timestamp: now_iso8601(),
            },
            frame_marker_id: "marker-persist".to_string(),
            status: SopRunStatus::Running,
            current_step: 0,
            total_steps: 2,
            started_at: now_iso8601(),
            completed_at: None,
            failure_reason: None,
            step_results: Vec::new(),
            waiting_since: None,
            llm_calls_saved: 0,
            revision: 0,
            revision_base: 0,
            decided_mode: None,
            decisions: std::collections::BTreeMap::new(),
        };
        engine.active_runs.insert(run.run_id.clone(), run.clone());

        // First persist lands at revision 0.
        engine.persist_active("r-persist");
        assert_eq!(store.load_run("r-persist").unwrap().unwrap().revision, 0);

        // Advancing the run and persisting again is a divergent state at the next
        // revision. The old revision-0-always wiring would have had this rejected
        // as a same-revision conflict and silently kept the stale snapshot.
        run.current_step = 1;
        engine.active_runs.insert(run.run_id.clone(), run.clone());
        engine.persist_active("r-persist");
        let after = store.load_run("r-persist").unwrap().unwrap();
        assert_eq!(after.revision, 1);
        assert_eq!(after.run.current_step, 1, "latest state persisted");

        // The terminal write advances again, is accepted, and leaves no active run.
        run.status = SopRunStatus::Completed;
        run.completed_at = Some(now_iso8601());
        engine.persist_terminal(&run).unwrap();
        assert!(
            store.load_active_runs().unwrap().is_empty(),
            "terminal excluded from active"
        );
        assert_eq!(store.load_run("r-persist").unwrap().unwrap().revision, 2);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn deterministic_active_run_persists_and_restores_before_terminal() {
        use super::super::store::SqliteRunStore;
        let path =
            std::env::temp_dir().join(format!("zc-sop-det-restore-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = std::sync::Arc::new(SqliteRunStore::open(&path).unwrap());

        let mut engine = SopEngine::new(SopConfig::default()).with_store(store.clone());
        engine.set_sops_for_test(vec![deterministic_sop("det-sop")]);

        // Start: the first deterministic step (Running) must be persisted as active,
        // not only on terminal completion.
        let action = engine.start_run("det-sop", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();
        let active = store.load_active_runs().unwrap();
        assert_eq!(
            active.len(),
            1,
            "deterministic start must persist an active run"
        );
        assert_eq!(active[0].run.run_id, run_id);
        assert_eq!(active[0].run.current_step, 1);

        // Advance into the checkpoint: still non-terminal, must stay persisted in
        // the shared store (not only in the deterministic state file).
        let action = engine
            .advance_deterministic_step(&run_id, serde_json::json!({"r": 1}), None)
            .unwrap();
        assert!(matches!(action, SopRunAction::CheckpointWait { .. }));
        let stored = store.load_run(&run_id).unwrap().unwrap();
        assert_eq!(stored.run.current_step, 2);
        assert_eq!(stored.run.status, SopRunStatus::PausedCheckpoint);

        // Simulate a daemon restart mid-run: a fresh engine on the same store must
        // rehydrate the in-flight deterministic run (the gap this fixes).
        let mut restarted = SopEngine::new(SopConfig::default()).with_store(store.clone());
        restarted.restore_runs();
        assert!(
            restarted.active_runs().contains_key(&run_id),
            "deterministic in-flight run must rehydrate after restart"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn restored_policied_checkpoint_replays_request_route() {
        use zeroclaw_config::schema::ApprovalPolicyConfig;

        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let adapter = std::sync::Arc::new(RecordingRouteAdapter {
            calls: calls.clone(),
        });
        let broker = std::sync::Arc::new(crate::sop::approval::ApprovalBroker::with_route(adapter));
        let mut config = SopConfig::default();
        config.approval.policies.insert(
            "prod".to_string(),
            ApprovalPolicyConfig {
                required_group: None,
                quorum: 0,
                request_route: Some("discord.ops:123456789".to_string()),
                escalation_route: None,
            },
        );
        let mut sop = deterministic_sop("det-restore-route");
        sop.steps[1].policy = Some("prod".to_string());

        let mut source = engine_with_config_sops(config.clone(), vec![sop.clone()])
            .with_store(store.clone())
            .with_approval_broker(broker.clone());
        let action = source
            .start_run("det-restore-route", manual_event())
            .unwrap();
        let run_id = extract_run_id(&action).to_string();
        let action = source
            .advance_deterministic_step(&run_id, serde_json::json!({"step": 1}), None)
            .unwrap();
        assert!(matches!(action, SopRunAction::CheckpointWait { .. }));
        assert_eq!(calls.lock().unwrap().len(), 1, "initial park delivers once");

        // Model a daemon exit after persistence but before the external adapter's
        // fire-and-forget delivery completes. Only the restored engine may send.
        calls.lock().unwrap().clear();
        let mut restarted = engine_with_config_sops(config, vec![sop])
            .with_store(store)
            .with_approval_broker(broker);
        restarted.restore_runs();

        assert_eq!(
            restarted.get_run(&run_id).map(|run| run.status),
            Some(SopRunStatus::PausedCheckpoint)
        );
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            [(
                crate::sop::approval::ApprovalNoticeKind::Request,
                "discord.ops:123456789".to_string(),
                run_id,
                "det-restore-route".to_string(),
                2
            )],
            "restore replays the persisted checkpoint through its request route"
        );
    }

    #[test]
    fn deny_checkpoint_goto_continuation_respects_per_sop_cap() {
        // A denied checkpoint whose `on_failure = Goto` CONTINUES execution, so it must
        // pass the same capped store CAS as every other resume-to-continue path. With
        // max_concurrent = 1 and the slot already taken, denying a parked checkpoint
        // returns typed backpressure and leaves it parked - it does NOT resume above cap.
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let mut sop = deterministic_sop("det-cp");
        sop.max_concurrent = 1;
        sop.steps[1].on_failure = StepFailure::Goto { step: 3 };
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());

        let a = engine.start_run("det-cp", manual_event()).unwrap();
        let id_a = extract_run_id(&a).to_string();
        engine
            .advance_deterministic_step(&id_a, serde_json::json!("a1"), None)
            .unwrap();
        let b = engine.start_run("det-cp", manual_event()).unwrap();
        let id_b = extract_run_id(&b).to_string();
        engine
            .advance_deterministic_step(&id_b, serde_json::json!("b1"), None)
            .unwrap();
        assert_eq!(
            store.claim_counts("det-cp").unwrap(),
            (0, 0),
            "both parked at the checkpoint: no exec claim held"
        );

        // Approve A -> it takes the one slot.
        engine.approve_step(&id_a).unwrap();
        assert_eq!(
            store.claim_counts("det-cp").unwrap().0,
            1,
            "A holds the one slot"
        );

        // Deny B's checkpoint: its Goto continuation must be refused at capacity.
        let err = engine
            .decide_checkpoint(
                &id_b,
                ApprovalDecision::Deny {
                    reason: Some("nope".into()),
                },
            )
            .expect_err("a denied Goto continuation must be refused at capacity");
        assert!(
            err_is_resume_at_capacity(&err),
            "the refusal is typed capacity backpressure, not a fault: {err}"
        );
        assert_eq!(
            engine.get_run(&id_b).unwrap().status,
            SopRunStatus::PausedCheckpoint,
            "B stays paused at the checkpoint, re-resolvable"
        );
        assert_eq!(
            store.claim_counts("det-cp").unwrap().0,
            1,
            "still exactly one slot in use, not two"
        );
    }

    #[test]
    fn deny_checkpoint_retry_continuation_respects_global_cap() {
        // A denied checkpoint whose `on_failure = Retry` (budget remaining) CONTINUES,
        // so it is capped against the GLOBAL limit too. Two SOPs share
        // max_concurrent_total = 1; with the one global slot taken, denying a parked
        // checkpoint on the other returns typed backpressure and stays parked. A
        // terminal denial (Fail, or Retry exhausted) would instead stay uncapped.
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let mut s1 = deterministic_sop("det-a");
        s1.max_concurrent = 1;
        let mut s2 = deterministic_sop("det-b");
        s2.max_concurrent = 1;
        s2.steps[1].on_failure = StepFailure::Retry { max: 3 };
        let cfg = SopConfig {
            max_concurrent_total: 1,
            ..SopConfig::default()
        };
        let mut engine = engine_with_config_sops(cfg, vec![s1, s2]).with_store(store.clone());

        let a = engine.start_run("det-a", manual_event()).unwrap();
        let id_a = extract_run_id(&a).to_string();
        engine
            .advance_deterministic_step(&id_a, serde_json::json!("a1"), None)
            .unwrap();
        let b = engine.start_run("det-b", manual_event()).unwrap();
        let id_b = extract_run_id(&b).to_string();
        engine
            .advance_deterministic_step(&id_b, serde_json::json!("b1"), None)
            .unwrap();

        // Approve det-a -> it takes the one global slot.
        engine.approve_step(&id_a).unwrap();
        assert_eq!(
            store.claim_counts("det-a").unwrap().1,
            1,
            "the one global slot is taken"
        );

        // Deny det-b's checkpoint: its Retry continuation is refused at the global cap.
        let err = engine
            .decide_checkpoint(
                &id_b,
                ApprovalDecision::Deny {
                    reason: Some("nope".into()),
                },
            )
            .expect_err("a denied Retry continuation must be refused at the global cap");
        assert!(
            err_is_resume_at_capacity(&err),
            "the refusal is typed capacity backpressure: {err}"
        );
        assert_eq!(
            engine.get_run(&id_b).unwrap().status,
            SopRunStatus::PausedCheckpoint,
            "det-b stays paused, re-resolvable"
        );
        assert_eq!(
            store.claim_counts("det-b").unwrap().1,
            1,
            "still exactly one global slot in use, not two"
        );
    }

    #[test]
    fn deny_checkpoint_routes_through_on_failure_goto() {
        // A denied checkpoint takes the failure path: the checkpoint step is
        // recorded Failed and routed through its `on_failure`. With a Goto, the
        // run continues at the authored failure-handler step, not the success
        // successor and not a whole-run cancel.
        let mut sop = deterministic_sop("det-cp-deny-goto");
        sop.steps[1].on_failure = StepFailure::Goto { step: 3 };
        let mut engine = engine_with_sops(vec![sop]);
        let action = engine
            .start_run("det-cp-deny-goto", manual_event())
            .unwrap();
        let run_id = extract_run_id(&action).to_string();

        engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1-out"), None)
            .unwrap();
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint
        );

        let action = engine
            .decide_checkpoint(
                &run_id,
                ApprovalDecision::Deny {
                    reason: Some("not acceptable".into()),
                },
            )
            .unwrap();
        assert!(
            matches!(action, SopRunAction::DeterministicStep { ref step, .. } if step.number == 3),
            "denying a checkpoint with on_failure=Goto must route to the failure-handler step"
        );
        let cp = engine
            .get_run(&run_id)
            .unwrap()
            .step_results
            .iter()
            .find(|r| r.step_number == 2)
            .expect("checkpoint step recorded");
        assert_eq!(cp.status, SopStepStatus::Failed);
    }

    #[test]
    fn deny_checkpoint_goto_rolls_back_when_active_save_fails() {
        let store = std::sync::Arc::new(FailingAppendStore {
            inner: InMemoryRunStore::new(),
            fail: std::sync::atomic::AtomicBool::new(false),
            fail_save: std::sync::atomic::AtomicBool::new(false),
            fail_finish: std::sync::atomic::AtomicBool::new(false),
        });
        let mut sop = deterministic_sop("det-cp-deny-goto-save-fail");
        sop.steps[1].on_failure = StepFailure::Goto { step: 3 };
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let action = engine
            .start_run("det-cp-deny-goto-save-fail", manual_event())
            .unwrap();
        let run_id = extract_run_id(&action).to_string();
        engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1-out"), None)
            .unwrap();

        let before = engine.get_run(&run_id).unwrap();
        let prior_waiting_since = before.waiting_since.clone();
        let prior_step_results = before.step_results.len();
        let prior_current_step = before.current_step;
        assert_eq!(
            store.claim_counts("det-cp-deny-goto-save-fail").unwrap(),
            (0, 0),
            "the checkpoint must be durably parked before the save failure is injected"
        );

        store
            .fail_save
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let err = engine
            .decide_checkpoint(&run_id, ApprovalDecision::Deny { reason: None })
            .expect_err("active save failure must reject the denied checkpoint transition");
        assert!(
            err.to_string()
                .contains("failed to persist checkpoint denial transition"),
            "unexpected error: {err}"
        );

        let restored = engine.get_run(&run_id).unwrap();
        assert_eq!(restored.status, SopRunStatus::PausedCheckpoint);
        assert_eq!(restored.current_step, prior_current_step);
        assert_eq!(restored.waiting_since, prior_waiting_since);
        assert_eq!(restored.step_results.len(), prior_step_results);
        assert_eq!(
            store.claim_counts("det-cp-deny-goto-save-fail").unwrap(),
            (0, 0),
            "the claim reacquired for the rejected denial must be released"
        );
        let events = store.list_events(&run_id).unwrap();
        assert!(
            !events.iter().any(|event| event.kind == "checkpoint_denied"),
            "a failed denied-checkpoint transition must not emit checkpoint_denied: {events:?}"
        );
    }

    #[test]
    fn deny_checkpoint_retry_rolls_back_when_active_save_fails() {
        let store = std::sync::Arc::new(FailingAppendStore {
            inner: InMemoryRunStore::new(),
            fail: std::sync::atomic::AtomicBool::new(false),
            fail_save: std::sync::atomic::AtomicBool::new(false),
            fail_finish: std::sync::atomic::AtomicBool::new(false),
        });
        let mut sop = deterministic_sop("det-cp-deny-retry-save-fail");
        sop.steps[1].on_failure = StepFailure::Retry { max: 2 };
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let action = engine
            .start_run("det-cp-deny-retry-save-fail", manual_event())
            .unwrap();
        let run_id = extract_run_id(&action).to_string();
        engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1-out"), None)
            .unwrap();

        let before = engine.get_run(&run_id).unwrap();
        let prior_waiting_since = before.waiting_since.clone();
        let prior_step_results = before.step_results.len();
        let prior_current_step = before.current_step;
        assert_eq!(
            store.claim_counts("det-cp-deny-retry-save-fail").unwrap(),
            (0, 0),
            "the checkpoint must be durably parked before the save failure is injected"
        );

        store
            .fail_save
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let err = engine
            .decide_checkpoint(&run_id, ApprovalDecision::Deny { reason: None })
            .expect_err("active save failure must reject the denied checkpoint retry");
        assert!(
            err.to_string()
                .contains("failed to persist checkpoint denial transition"),
            "unexpected error: {err}"
        );

        let restored = engine.get_run(&run_id).unwrap();
        assert_eq!(restored.status, SopRunStatus::PausedCheckpoint);
        assert_eq!(restored.current_step, prior_current_step);
        assert_eq!(restored.waiting_since, prior_waiting_since);
        assert_eq!(restored.step_results.len(), prior_step_results);
        assert_eq!(
            store.claim_counts("det-cp-deny-retry-save-fail").unwrap(),
            (0, 0),
            "the claim reacquired for the rejected retry denial must be released"
        );
        let events = store.list_events(&run_id).unwrap();
        assert!(
            !events.iter().any(|event| event.kind == "checkpoint_denied"),
            "a failed denied-checkpoint retry must not emit checkpoint_denied: {events:?}"
        );
    }

    #[test]
    fn deny_checkpoint_defaults_to_terminal_failure() {
        // With the default on_failure (Fail), a denied checkpoint terminates the
        // run Failed. This is distinct from Cancelled: the operator declined and
        // no failure handler was authored, so the run failed.
        let mut engine = engine_with_sops(vec![deterministic_sop("det-cp-deny-fail")]);
        let action = engine
            .start_run("det-cp-deny-fail", manual_event())
            .unwrap();
        let run_id = extract_run_id(&action).to_string();

        engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1-out"), None)
            .unwrap();
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::PausedCheckpoint
        );

        let action = engine
            .decide_checkpoint(&run_id, ApprovalDecision::Deny { reason: None })
            .unwrap();
        assert!(
            matches!(action, SopRunAction::Failed { .. }),
            "denying a checkpoint with default on_failure must fail the run"
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            SopRunStatus::Failed
        );
    }

    #[test]
    fn deny_checkpoint_keeps_claim_when_terminal_persist_fails() {
        let store = std::sync::Arc::new(FailingAppendStore {
            inner: InMemoryRunStore::new(),
            fail: std::sync::atomic::AtomicBool::new(false),
            fail_save: std::sync::atomic::AtomicBool::new(false),
            fail_finish: std::sync::atomic::AtomicBool::new(false),
        });
        let mut sop = deterministic_sop("det-cp-deny-finish-fail");
        sop.max_concurrent = 1;
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let action = engine
            .start_run("det-cp-deny-finish-fail", manual_event())
            .unwrap();
        let run_id = extract_run_id(&action).to_string();
        engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1-out"), None)
            .unwrap();

        let before = engine.get_run(&run_id).unwrap();
        let prior_waiting_since = before.waiting_since.clone();
        let prior_step_results = before.step_results.len();
        let prior_current_step = before.current_step;
        assert_eq!(
            store.claim_counts("det-cp-deny-finish-fail").unwrap(),
            (0, 0),
            "a durably parked checkpoint starts without an execution claim"
        );

        store
            .fail_finish
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let err = engine
            .decide_checkpoint(&run_id, ApprovalDecision::Deny { reason: None })
            .expect_err("terminal persistence failure must reject the decision");
        assert!(err.to_string().contains("injected finish failure"));

        let restored = engine.get_run(&run_id).unwrap();
        assert_eq!(restored.status, SopRunStatus::PausedCheckpoint);
        assert_eq!(restored.current_step, prior_current_step);
        assert_eq!(restored.waiting_since, prior_waiting_since);
        assert_eq!(restored.step_results.len(), prior_step_results);
        assert_eq!(
            store.claim_counts("det-cp-deny-finish-fail").unwrap(),
            (1, 1),
            "a failed terminal write keeps the reacquired claim fail-closed"
        );
    }

    #[test]
    fn deny_checkpoint_preflights_invalid_failure_goto_without_mutation() {
        let store = std::sync::Arc::new(InMemoryRunStore::new());
        let mut sop = deterministic_sop("det-cp-deny-invalid-goto");
        sop.steps[1].on_failure = StepFailure::Goto { step: 99 };
        let mut engine = engine_with_sops(vec![sop]).with_store(store.clone());
        let action = engine
            .start_run("det-cp-deny-invalid-goto", manual_event())
            .unwrap();
        let run_id = extract_run_id(&action).to_string();
        engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1-out"), None)
            .unwrap();

        let before = engine.get_run(&run_id).unwrap();
        let prior_waiting_since = before.waiting_since.clone();
        let prior_step_results = before.step_results.len();
        let prior_current_step = before.current_step;
        let err = engine
            .decide_checkpoint(&run_id, ApprovalDecision::Deny { reason: None })
            .expect_err("an invalid failure-route target must be rejected before mutation");
        assert!(err.to_string().contains("step 99"));

        let restored = engine.get_run(&run_id).unwrap();
        assert_eq!(restored.status, SopRunStatus::PausedCheckpoint);
        assert_eq!(restored.current_step, prior_current_step);
        assert_eq!(restored.waiting_since, prior_waiting_since);
        assert_eq!(restored.step_results.len(), prior_step_results);
        assert_eq!(
            store.claim_counts("det-cp-deny-invalid-goto").unwrap(),
            (0, 0),
            "preflight must not acquire a claim for an invalid failure route"
        );
        assert!(
            !store
                .list_events(&run_id)
                .unwrap()
                .iter()
                .any(|event| event.kind == "checkpoint_denied"),
            "an invalid route must not leave a denied-checkpoint event behind"
        );
    }

    #[test]
    fn decide_checkpoint_approve_matches_approve_step() {
        // Approve through the unified decision entry point must behave exactly
        // like approve_step: resume to the next step down the success edge.
        let mut engine = engine_with_sops(vec![deterministic_sop("det-cp-approve")]);
        let action = engine.start_run("det-cp-approve", manual_event()).unwrap();
        let run_id = extract_run_id(&action).to_string();

        engine
            .advance_deterministic_step(&run_id, serde_json::json!("s1-out"), None)
            .unwrap();
        let action = engine
            .decide_checkpoint(&run_id, ApprovalDecision::Approve)
            .unwrap();
        assert!(
            matches!(action, SopRunAction::DeterministicStep { ref step, .. } if step.number == 3),
            "approving via decide_checkpoint must resume to the next step"
        );
    }

    #[test]
    fn engine_restores_finished_runs_from_store() {
        use super::super::store::SqliteRunStore;
        let path = std::env::temp_dir().join(format!(
            "zc-sop-engine-restore-fin-{}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let store = std::sync::Arc::new(SqliteRunStore::open(&path).unwrap());

        // Persist a terminal run: saved active, then finished with a bumped revision.
        let base = SopRun {
            run_id: "r-done".to_string(),
            sop_name: "deploy".to_string(),
            initiating_agent: None,
            memory_owner: None,
            trigger_event: SopEvent {
                source: SopTriggerSource::Manual,
                topic: None,
                payload: None,
                timestamp: now_iso8601(),
            },
            frame_marker_id: "marker-done".to_string(),
            status: SopRunStatus::Running,
            current_step: 0,
            total_steps: 1,
            started_at: now_iso8601(),
            completed_at: None,
            failure_reason: None,
            step_results: Vec::new(),
            waiting_since: None,
            llm_calls_saved: 0,
            revision: 0,
            revision_base: 0,
            decided_mode: None,
            decisions: std::collections::BTreeMap::new(),
        };
        store
            .save_run(&PersistedRun::new(
                base.clone(),
                now_iso8601(),
                SopTriggerSource::Manual,
            ))
            .unwrap();
        let mut terminal = base;
        terminal.status = SopRunStatus::Completed;
        terminal.completed_at = Some(now_iso8601());
        let mut persisted = PersistedRun::new(terminal, now_iso8601(), SopTriggerSource::Manual);
        persisted.revision = 1;
        store.finish_run("r-done", &persisted).unwrap();

        // A fresh engine seeds its retention window from the store's terminal set.
        let mut engine = SopEngine::new(SopConfig::default()).with_store(store);
        engine.restore_runs();
        assert!(
            !engine.active_runs().contains_key("r-done"),
            "terminal run must not rehydrate as active"
        );
        let finished = engine.finished_runs(None);
        assert_eq!(
            finished.len(),
            1,
            "terminal run seeded into retention window"
        );
        assert_eq!(finished[0].run_id, "r-done");
        assert_eq!(finished[0].status, SopRunStatus::Completed);
        let _ = std::fs::remove_file(&path);
    }
}
