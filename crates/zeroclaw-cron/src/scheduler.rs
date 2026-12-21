use crate::cron::{
    CronJob, DeliveryConfig, JobType, Schedule, SessionTarget, clear_stale_locks,
    next_run_for_schedule, skip_missed_run, sync_declarative_jobs,
};
use crate::live_config_authority::{
    AgentExecutionAdmission, AgentExecutionCapability, AgentExecutionSelection,
};
use crate::security::SecurityPolicy;
use crate::store::{
    RunCompletionAction, claim_scheduled_job_with_token, finish_agent_claim,
    persist_manual_run_result, persist_run_completion_state, persist_run_result,
    release_job_for_token,
};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use futures_util::stream::{self, FuturesUnordered, StreamExt};
use std::process::Stdio;
use std::sync::Arc;
use tokio::time::{self, Duration};
use tokio_util::sync::CancellationToken;
use zeroclaw_api::runtime_traits::RuntimeAdapter;
use zeroclaw_config::schema::Config;
use zeroclaw_config::schema::CronShellOutputFormat;
use zeroclaw_log::Instrument;

const MIN_POLL_SECONDS: u64 = 5;
const SHELL_JOB_TIMEOUT_SECS: u64 = 120;
const SCHEDULER_COMPONENT: &str = "scheduler";
const CRON_AGENT_DEFAULT_EXCLUDED_TOOLS: &[&str] = &[
    "cron_add",
    "cron_update",
    "cron_remove",
    "cron_run",
    "schedule",
];

/// Type alias for the optional broadcast sender used to push cron results
/// to connected dashboard/SSE clients.
pub type EventBroadcast = Option<tokio::sync::broadcast::Sender<serde_json::Value>>;

#[must_use]
pub fn is_no_reply_sentinel(output: &str) -> bool {
    let trimmed = output.trim();
    if trimmed.eq_ignore_ascii_case("NO_REPLY") {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    // Legacy form (`NO_REPLY: ...`) is documented as "treated as INFO".
    if lower.starts_with("no_reply:") {
        return true;
    }
    // Kinded form (`NO_REPLY[KIND]: ...`): only the informational kind is a
    // "nothing to report" sentinel. REFUSE / FAIL (and any other/unknown kind)
    // carry operator-visible meaning and must be delivered, not suppressed.
    if let Some(rest) = lower.strip_prefix("no_reply[") {
        if let Some((kind, _)) = rest.split_once(']') {
            return kind.trim() == "info";
        }
        // Malformed `NO_REPLY[...` with no closing bracket: not a clean
        // sentinel — deliver it rather than guess.
        return false;
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnounceDecision {
    /// Send the output to the configured channel.
    Deliver,
    /// Suppress delivery: the output is a quiet `NO_REPLY` sentinel.
    SuppressNoReply,
}

impl AnnounceDecision {
    /// True when the announcement should actually be sent to the channel.
    #[must_use]
    pub fn should_deliver(self) -> bool {
        matches!(self, AnnounceDecision::Deliver)
    }
}

/// Decide whether an announce-mode output should be delivered or suppressed.
/// Suppresses only the *quiet* `NO_REPLY` forms (see [`is_no_reply_sentinel`]);
/// failure/refusal kinds and all real content are delivered.
#[must_use]
pub fn announce_delivery_decision(output: &str) -> AnnounceDecision {
    if is_no_reply_sentinel(output) {
        AnnounceDecision::SuppressNoReply
    } else {
        AnnounceDecision::Deliver
    }
}

#[derive(Clone, Copy)]
pub enum CronDeliveryContext {
    Scheduled,
    ToolManual,
    GatewayManual,
    RpcManual,
}

impl CronDeliveryContext {
    fn failure_message(self, best_effort: bool) -> &'static str {
        match (self, best_effort) {
            (Self::Scheduled, true) => "Cron delivery failed (best_effort)",
            (Self::Scheduled, false) => "Cron delivery failed",
            (Self::ToolManual, true) => "cron_run delivery failed (best_effort)",
            (Self::ToolManual, false) => "cron_run delivery failed",
            (Self::GatewayManual, true) => "manual cron trigger delivery failed (best_effort)",
            (Self::GatewayManual, false) => "manual cron trigger delivery failed",
            (Self::RpcManual, true) => "RPC cron trigger delivery failed (best_effort)",
            (Self::RpcManual, false) => "RPC cron trigger delivery failed",
        }
    }
}

pub struct ManualCronRunResult {
    pub job_id: String,
    pub success: bool,
    pub status: String,
    pub output: String,
    pub duration_ms: i64,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
}

/// How the configured delivery attempt for a run resolved — the delivery
/// axis of the separated run-outcome triple.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryDisposition {
    /// The job configures no delivery; nothing was attempted.
    NotRequired,
    /// The announcement was handed to the channel delivery function.
    Delivered,
    /// The delivery attempt failed.
    Failed,
    /// Delivery was configured but deliberately withheld (NO_REPLY sentinel).
    Skipped,
}

impl DeliveryDisposition {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotRequired => "not_required",
            Self::Delivered => "delivered",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }
}

#[derive(Debug)]
enum CronExecutionOutcome {
    Executed { success: bool, output: String },
    SkippedByPrecondition { output: String },
    PreconditionFailed { output: String },
}

impl CronExecutionOutcome {
    fn into_compatibility_result(self) -> (bool, String) {
        match self {
            Self::Executed { success, output } => (success, output),
            Self::SkippedByPrecondition { output } => (true, output),
            Self::PreconditionFailed { output } => (false, output),
        }
    }
}

async fn classify_execution(
    config: &Config,
    job: &CronJob,
    outcome: CronExecutionOutcome,
    context: CronDeliveryContext,
) -> CronDeliveryOutcome {
    match outcome {
        CronExecutionOutcome::Executed { success, output } => {
            deliver_and_classify_run_result(config, job, success, output, context).await
        }
        CronExecutionOutcome::SkippedByPrecondition { output } => CronDeliveryOutcome {
            success: true,
            status: "skipped_precondition".into(),
            output,
            execution: "skipped_precondition",
            delivery: DeliveryDisposition::NotRequired,
        },
        CronExecutionOutcome::PreconditionFailed { output } => {
            let mut classified =
                deliver_and_classify_run_result(config, job, false, output, context).await;
            classified.status = "precondition_failed".into();
            classified.execution = "precondition_failed";
            classified
        }
    }
}

pub struct CronDeliveryOutcome {
    pub success: bool,
    pub status: String,
    pub output: String,
    /// Execution axis: `ok`, `error`, `skipped_precondition`, or
    /// `precondition_failed`, independent of delivery.
    pub execution: &'static str,
    /// Delivery axis of the run-outcome triple.
    pub delivery: DeliveryDisposition,
}

/// The single derivation boundary for the rollup `status`: computed from
/// the outcome triple's execution and delivery axes plus the job's
/// best-effort delivery policy, never written independently. Vocabulary is
/// unchanged: `ok | degraded | error` (`skipped` is written only by the
/// missed-run path, which records no outcome triple).
pub(crate) fn rollup_status(
    execution: &str,
    delivery: DeliveryDisposition,
    best_effort: bool,
) -> &'static str {
    if execution != "ok" {
        return "error";
    }
    match delivery {
        DeliveryDisposition::Failed => {
            if best_effort {
                "degraded"
            } else {
                "error"
            }
        }
        DeliveryDisposition::NotRequired
        | DeliveryDisposition::Delivered
        | DeliveryDisposition::Skipped => "ok",
    }
}

pub async fn deliver_and_classify_run_result(
    config: &Config,
    job: &CronJob,
    success: bool,
    mut output: String,
    context: CronDeliveryContext,
) -> CronDeliveryOutcome {
    // The execution axis is fixed before delivery runs: a later delivery
    // failure can downgrade the rollup `status`, never the execution fact.
    let execution = if success { "ok" } else { "error" };

    let delivery = match deliver_if_configured(config, job, &output).await {
        Ok(disposition) => disposition,
        Err(e) => {
            // Cron add-time accepts dangling delivery refs (the job's channel
            // may not be provisioned yet); the loudly-logged warn here is
            // the scheduler-side half of that contract. Manual trigger paths
            // share this classifier so status history cannot drift again.
            let channel = job.delivery.channel.as_deref().unwrap_or("");
            let target = job.delivery.to.as_deref().unwrap_or("");
            let delivery_error = e.to_string();

            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "job_id": job.id,
                        "agent_alias": job.agent_alias,
                        "channel": channel,
                        "target": target,
                        "error": delivery_error
                    })),
                context.failure_message(job.delivery.best_effort)
            );

            if output.trim().is_empty() {
                output = format!("delivery failed: {delivery_error}");
            } else {
                output.push_str("\n\ndelivery failed: ");
                output.push_str(&delivery_error);
            }
            DeliveryDisposition::Failed
        }
    };

    // Both the rollup and the merged success flag are DERIVED from the
    // triple plus the delivery policy — nothing writes them independently.
    let status = rollup_status(execution, delivery, job.delivery.best_effort).to_string();
    let success =
        execution == "ok" && (delivery != DeliveryDisposition::Failed || job.delivery.best_effort);

    CronDeliveryOutcome {
        success,
        status,
        output,
        execution,
        delivery,
    }
}

pub async fn run_manual_job(
    config: &Config,
    job: &CronJob,
    context: CronDeliveryContext,
    event_tx: &EventBroadcast,
) -> ManualCronRunResult {
    run_manual_job_with_selection(config, job, context, event_tx, None).await
}

/// The selection witness must be captured before reading `job` from storage.
pub async fn run_manual_job_with_selection(
    config: &Config,
    job: &CronJob,
    context: CronDeliveryContext,
    event_tx: &EventBroadcast,
    execution_selection: Option<AgentExecutionSelection>,
) -> ManualCronRunResult {
    let started_at = Utc::now();
    // Gateway and RPC callers do not hold a claim. Acquire the same tokened
    // claim as the scheduler before dispatch; the cron_run tool uses its own
    // ownership-qualified guard and enters through the private adapters below.
    let Some(mut claim) = claim_due_jobs(config, vec![job.clone()]).pop() else {
        return ManualCronRunResult {
            job_id: job.id.clone(),
            success: false,
            status: "error".into(),
            output: crate::i18n::get_required_cli_string_with_args(
                "cron-manual-unavailable",
                &[("id", &job.id)],
            ),
            duration_ms: 0,
            started_at,
            finished_at: Utc::now(),
        };
    };
    claim.execution_started = true;
    let result = run_manual_job_inner(
        config,
        &claim.job,
        context,
        event_tx,
        None,
        false,
        None,
        execution_selection,
        claim.token.as_deref(),
    )
    .await;
    claim.execution_started = false;
    result
}

pub(crate) async fn run_manual_job_with_runtime_and_selection(
    config: &Config,
    job: &CronJob,
    context: CronDeliveryContext,
    event_tx: &EventBroadcast,
    runtime: &dyn RuntimeAdapter,
    approved: bool,
    execution_selection: Option<AgentExecutionSelection>,
    claim_token: &str,
) -> ManualCronRunResult {
    run_manual_job_inner(
        config,
        job,
        context,
        event_tx,
        Some(runtime),
        approved,
        None,
        execution_selection,
        Some(claim_token),
    )
    .await
}

/// Manual dispatch for a tool bound to the owning entry point's sources.
/// Lifecycle selection, policy resolution, retries and history remain shared
/// with the unbound config-backed adapter.
pub(crate) async fn run_manual_job_with_capabilities(
    config: &Config,
    job: &CronJob,
    context: CronDeliveryContext,
    event_tx: &EventBroadcast,
    runtime: &dyn RuntimeAdapter,
    approved: bool,
    capabilities: &crate::composition::RuntimeCapabilities,
    execution_selection: Option<AgentExecutionSelection>,
    claim_token: &str,
) -> ManualCronRunResult {
    run_manual_job_inner(
        config,
        job,
        context,
        event_tx,
        Some(runtime),
        approved,
        Some(capabilities),
        execution_selection,
        Some(claim_token),
    )
    .await
}

fn claimed_job_is_current(config: &Config, job: &CronJob, token: &str) -> bool {
    match crate::store::claimed_execution_matches(config, job, token) {
        Ok(matches) => matches,
        Err(error) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(
                        ::serde_json::json!({"job_id": job.id, "error": error.to_string()})
                    ),
                "Cron job: failed to verify claimed execution"
            );
            false
        }
    }
}

async fn run_manual_job_inner(
    config: &Config,
    job: &CronJob,
    context: CronDeliveryContext,
    event_tx: &EventBroadcast,
    runtime: Option<&dyn RuntimeAdapter>,
    approved: bool,
    capabilities: Option<&crate::composition::RuntimeCapabilities>,
    execution_selection: Option<AgentExecutionSelection>,
    claim_token: Option<&str>,
) -> ManualCronRunResult {
    let started_at = Utc::now();
    let (agent_alias, execution_admission, effective_config) =
        match resolve_execution_target(config, job, execution_selection.as_ref()) {
            Ok(target) => target,
            Err(error) => {
                if resolve_owning_agent(config, job).is_none() {
                    let output = format!("cron job {id:?}: {NO_OWNER_MESSAGE}", id = job.id);
                    let finished_at = Utc::now();
                    if let Err(e) = super::store::record_last_run_with_status(
                        config,
                        &job.id,
                        finished_at,
                        "error",
                        &output,
                    ) {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(
                                ::serde_json::json!({"job_id": job.id, "error": format!("{}", e)})
                            ),
                            "manual cron trigger: failed to record refusal"
                        );
                    }
                    if let Some(tx) = event_tx {
                        let _ = tx.send(serde_json::json!({
                            "type": "cron_result",
                            "job_id": job.id,
                            "success": false,
                            "output": &output,
                            "manual": true,
                            "timestamp": finished_at.to_rfc3339(),
                        }));
                    }
                    return ManualCronRunResult {
                        job_id: job.id.clone(),
                        success: false,
                        status: "error".to_string(),
                        output,
                        duration_ms: (finished_at - started_at).num_milliseconds(),
                        started_at,
                        finished_at,
                    };
                }
                return ManualCronRunResult {
                    job_id: job.id.clone(),
                    success: false,
                    status: "error".to_string(),
                    output: format!("cron target admission failed: {error}"),
                    duration_ms: 0,
                    started_at,
                    finished_at: Utc::now(),
                };
            }
        };
    let matches =
        claim_token.is_some_and(|token| claimed_job_is_current(&effective_config, job, token));
    if !matches {
        return ManualCronRunResult {
            job_id: job.id.clone(),
            success: false,
            status: "error".into(),
            output: crate::i18n::get_required_cli_string_with_args(
                "cron-manual-unavailable",
                &[("id", &job.id)],
            ),
            duration_ms: 0,
            started_at,
            finished_at: Utc::now(),
        };
    }
    let executing_agent = Some(agent_alias);
    let execution = execute_job_now_with_runtime(
        &effective_config,
        job,
        runtime,
        approved,
        capabilities,
        execution_admission.clone(),
    )
    .await;
    let finished_at = Utc::now();
    let duration_ms = (finished_at - started_at).num_milliseconds();
    let outcome = classify_execution(&effective_config, job, execution, context).await;

    let run_principal = zeroclaw_api::ingress::InternalPrincipal::Cron {
        job_id: job.id.clone(),
        job_name: job.name.clone(),
    };
    if let Err(e) = persist_manual_run_result(
        &effective_config,
        job,
        started_at,
        finished_at,
        &outcome.status,
        crate::store::RunOutcomes {
            execution: outcome.execution,
            delivery: outcome.delivery.as_str(),
            // No conversation binding exists yet; every run records the
            // explicit absence rather than an empty guess.
            persistence: "not_bound",
        },
        // Immutable provenance from the same job snapshot the run was
        // dispatched with: what a later rename can no longer rewrite.
        crate::store::RunProvenance {
            principal: Some(&run_principal),
            executing_agent: executing_agent.as_deref(),
            job_source: Some(&job.source),
        },
        Some(&outcome.output),
        duration_ms,
    ) {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({"job_id": job.id, "error": format!("{}", e)})),
            "manual cron trigger: failed to persist run history"
        );
    }

    // A quiet `NO_REPLY` result is withheld from live subscribers, as on
    // channel delivery; run history above still records it.
    if let Some(tx) = event_tx
        && outcome.execution != "skipped_precondition"
        && announce_delivery_decision(&outcome.output).should_deliver()
    {
        let _ = tx.send(serde_json::json!({
            "type": "cron_result",
            "job_id": job.id,
            "success": outcome.success,
            "output": &outcome.output,
            "manual": true,
            "timestamp": finished_at.to_rfc3339(),
        }));
    }

    ManualCronRunResult {
        job_id: job.id.clone(),
        success: outcome.success,
        status: outcome.status,
        output: outcome.output,
        duration_ms,
        started_at,
        finished_at,
    }
}

pub async fn run(
    config: Config,
    event_tx: EventBroadcast,
    cancel: CancellationToken,
) -> Result<()> {
    run_with_capability(config, event_tx, cancel, None).await
}

pub async fn run_with_capability(
    config: Config,
    event_tx: EventBroadcast,
    cancel: CancellationToken,
    execution_capability: Option<AgentExecutionCapability>,
) -> Result<()> {
    let poll_secs = config.reliability.scheduler_poll_secs.max(MIN_POLL_SECONDS);

    crate::health::mark_component_ok(SCHEDULER_COMPONENT);

    // ── Declarative job sync: reconcile config-defined jobs with the DB.
    let jobs_with_builtin = crate::store::effective_declarative_jobs(&config);

    match sync_declarative_jobs(&config, &jobs_with_builtin) {
        Ok(()) => {
            if !jobs_with_builtin.is_empty() {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(::serde_json::json!({"count": jobs_with_builtin.len()})),
                    "Synced declarative cron jobs from config"
                );
            }
        }
        Err(e) => ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
            "Failed to sync declarative cron jobs"
        ),
    }

    // ── Stale-lock recovery: any in-flight lock present at boot was left by a
    //    run that died with the previous process. Clear it so those jobs are
    //    eligible again instead of being wedged out of `due_jobs` forever.
    match clear_stale_locks(&config) {
        Ok(0) => {}
        Ok(cleared) => ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"cleared": cleared})),
            "Cleared stale cron in-flight locks at startup"
        ),
        Err(e) => ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
            "Failed to clear stale cron in-flight locks at startup"
        ),
    }

    if config.scheduler.catch_up_on_startup {
        catch_up_overdue_jobs(&config, &event_tx, execution_capability.clone()).await;
    } else {
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            "Scheduler startup: catch-up disabled by config"
        );
        skip_missed_jobs_on_startup(&config).await;
    }

    poll_due_jobs(
        &config,
        &event_tx,
        &cancel,
        execution_capability.as_ref(),
        SCHEDULER_COMPONENT,
        Duration::from_secs(poll_secs),
    )
    .await
}

/// Poll for due jobs every `poll_every` until `cancel` fires, running at most
/// `scheduler.max_concurrent` jobs at once across polls.
///
/// Polling goes on while jobs run, so a long job holds one slot and the other
/// due jobs start in the free ones. When a job finishes, its slot goes at once
/// to a job that was already due at the last poll; a job that falls due later,
/// the finished one included, waits for the next poll. At most
/// `scheduler.max_tasks` jobs start per poll, the refills after it included.
/// Jobs are claimed one at a time for free slots, and each claimed job starts
/// or is released right away, so no claim waits unstarted. A job that cannot
/// start is released and leaves its slot to the next due job. The runs live in
/// this future, not in spawned tasks: dropping the scheduler drops them, as
/// the daemon does when its shutdown grace ends. On cancellation no new job
/// starts, and the running jobs are driven to completion before the loop
/// returns.
async fn poll_due_jobs(
    config: &Config,
    event_tx: &EventBroadcast,
    cancel: &CancellationToken,
    execution_capability: Option<&AgentExecutionCapability>,
    component: &str,
    poll_every: Duration,
) -> Result<()> {
    let mut interval = time::interval(poll_every);
    interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut running = FuturesUnordered::new();
    let mut last_poll = Utc::now();
    // The jobs this poll may still start: each tick resets it to
    // `scheduler.max_tasks`, and the refills after a finished run draw on it.
    // The first tick fires at once, so it is set before anything starts.
    let mut poll_allowance = 0;

    loop {
        let (due_by, polled) = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                crate::health::mark_component_ok(component);
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(::serde_json::json!({"running": running.len()})),
                    "Cron scheduler shutting down via cancellation token"
                );
                while let Some((result, _execution_admission)) = running.next().await {
                    report_job_result(event_tx, result);
                }
                return Ok(());
            }
            Some((result, _execution_admission)) = running.next(), if !running.is_empty() => {
                report_job_result(event_tx, result);
                (last_poll, false)
            }
            _ = interval.tick() => {
                // Keep scheduler liveness fresh even when there are no due jobs.
                crate::health::mark_component_ok(component);
                last_poll = Utc::now();
                (last_poll, true)
            }
        };

        let execution_selection =
            execution_capability.map(AgentExecutionCapability::capture_selection);
        let selection_config = execution_selection
            .as_ref()
            .map(|selection| selection.config_handle().read().clone());
        let config = selection_config.as_ref().unwrap_or(config);
        if polled {
            poll_allowance = config.scheduler.max_tasks.max(1);
        }
        let free_slots = config
            .scheduler
            .max_concurrent
            .max(1)
            .saturating_sub(running.len());
        let to_start = free_slots.min(poll_allowance);
        if to_start == 0 {
            continue;
        }
        let jobs = match crate::store::due_jobs_for_execution(config, due_by) {
            Ok(jobs) => jobs,
            Err(e) => {
                crate::health::mark_component_error(component, e.to_string());
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "Scheduler query failed"
                );
                continue;
            }
        };
        // Count the jobs that start, not the rows picked. A job that is
        // refused (its target is not admitted, or its agent has no security
        // policy) is released inside `prepare_due_job` and leaves the slot to
        // the next due job. Each event scans the selection once, so a refused
        // job is claimed and released at most once per poll or finished run.
        let mut started = 0;
        for job in jobs {
            if started == to_start {
                break;
            }
            let Some(claim) = claim_due_job(config, job) else {
                continue;
            };
            if let Some(run) =
                prepare_due_job(config, claim, component, execution_selection.as_ref())
            {
                running.push(run);
                started += 1;
            }
        }
        poll_allowance -= started;
    }
}

use super::store::{NO_OWNER_MESSAGE, resolve_owning_agent};

fn resolve_execution_target(
    config: &Config,
    job: &CronJob,
    execution_selection: Option<&AgentExecutionSelection>,
) -> Result<(String, Option<AgentExecutionAdmission>, Config)> {
    // Resolve against the config used to select this payload. A later owner
    // must not inherit work that was queued for a different agent.
    let agent_alias = resolve_owning_agent(config, job)
        .map(str::to_owned)
        .with_context(|| {
            format!(
                "cron job {:?} has no owning agent; add the alias to an [agents.<x>].cron_jobs list",
                job.id
            )
        })?;
    let execution_admission = execution_selection
        .map(|selection| selection.resolve_and_admit(&agent_alias))
        .transpose()?;
    let effective_config = execution_admission
        .as_ref()
        .map(|admission| admission.config().as_ref().clone())
        .unwrap_or_else(|| config.clone());
    anyhow::ensure!(
        resolve_owning_agent(&effective_config, job) == Some(agent_alias.as_str()),
        "cron job {:?} changed owning agent after selection",
        job.id
    );
    Ok((agent_alias, execution_admission, effective_config))
}

/// Fetch **all** overdue jobs (ignoring `max_tasks`) and execute them.
/// Called once at scheduler startup so that jobs missed during downtime
/// (e.g. late boot, daemon restart) are caught up immediately.
async fn catch_up_overdue_jobs(
    config: &Config,
    event_tx: &EventBroadcast,
    execution_capability: Option<AgentExecutionCapability>,
) {
    let execution_selection = execution_capability
        .as_ref()
        .map(AgentExecutionCapability::capture_selection);
    let selection_config = execution_selection
        .as_ref()
        .map(|selection| selection.config_handle().read().clone());
    let config = selection_config.as_ref().unwrap_or(config);
    let now = Utc::now();
    let jobs = match crate::store::overdue_jobs_for_execution(config, now) {
        Ok(jobs) => jobs,
        Err(e) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "Startup catch-up query failed"
            );
            return;
        }
    };

    if jobs.is_empty() {
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            "Scheduler startup: no overdue jobs to catch up"
        );
        return;
    }

    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_attrs(::serde_json::json!({"count": jobs.len()})),
        "Scheduler startup: catching up overdue jobs"
    );

    let jobs = claim_due_jobs(config, jobs);
    process_due_jobs(
        config,
        jobs,
        SCHEDULER_COMPONENT,
        event_tx,
        execution_selection,
    )
    .await;

    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
        "Scheduler startup: catch-up complete"
    );
}

async fn skip_missed_jobs_on_startup(config: &Config) {
    let now = Utc::now();
    let jobs = match crate::store::overdue_jobs_for_execution(config, now) {
        Ok(jobs) => jobs,
        Err(e) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "Scheduler startup skip: query failed",
            );
            return;
        }
    };

    if jobs.is_empty() {
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            "Scheduler startup skip: no overdue jobs to advance",
        );
        return;
    }

    let mut skipped_recurring: u64 = 0;
    let mut skipped_oneshot: u64 = 0;

    for job in &jobs {
        let is_oneshot = matches!(job.schedule, Schedule::At { .. });
        match skip_missed_run(config, job, now) {
            Ok(()) => {
                if is_oneshot {
                    skipped_oneshot += 1;
                } else {
                    skipped_recurring += 1;
                }
            }
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "job_id": job.id,
                            "error": format!("{}", e),
                        })),
                    "Scheduler startup skip: failed to advance job",
                );
            }
        }
    }

    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(
            ::serde_json::json!({
                "total": jobs.len(),
                "skipped_recurring": skipped_recurring,
                "skipped_oneshot": skipped_oneshot,
            })
        ),
        "Scheduler startup skip: advanced overdue jobs without executing",
    );
}

pub async fn execute_job_now(config: &Config, job: &CronJob) -> (bool, String) {
    let Some(mut claim) = claim_due_jobs(config, vec![job.clone()]).pop() else {
        return (
            false,
            crate::i18n::get_required_cli_string_with_args(
                "cron-manual-unavailable",
                &[("id", &job.id)],
            ),
        );
    };
    let Some(token) = claim.token.as_deref() else {
        return (
            false,
            crate::i18n::get_required_cli_string_with_args(
                "cron-manual-unavailable",
                &[("id", &job.id)],
            ),
        );
    };
    if !claimed_job_is_current(config, &claim.job, token) {
        return (
            false,
            crate::i18n::get_required_cli_string_with_args(
                "cron-manual-unavailable",
                &[("id", &job.id)],
            ),
        );
    }
    claim.execution_started = true;
    let result = execute_job_now_with_runtime(config, &claim.job, None, false, None, None).await;
    claim.execution_started = false;
    result.into_compatibility_result()
}

async fn execute_job_now_with_runtime(
    config: &Config,
    job: &CronJob,
    runtime: Option<&dyn RuntimeAdapter>,
    approved: bool,
    capabilities: Option<&crate::composition::RuntimeCapabilities>,
    execution_admission: Option<AgentExecutionAdmission>,
) -> CronExecutionOutcome {
    // Reject orphaned declarative jobs: a declarative row whose canonical
    // config declaration has been removed must not execute through any
    // path (automatic polling or manual trigger).
    if job.source == "declarative" && !super::store::is_valid_declarative_owner(config, &job.id) {
        return CronExecutionOutcome::Executed {
            success: false,
            output: format!(
                "cron job {id:?} is an orphaned declarative entry \
                 (source = \"declarative\" but absent from live config); \
                 cannot execute",
                id = job.id
            ),
        };
    }
    use zeroclaw_log::Instrument;
    let Some(agent_alias) = resolve_owning_agent(config, job) else {
        return CronExecutionOutcome::Executed {
            success: false,
            output: format!("cron job {id:?}: {NO_OWNER_MESSAGE}", id = job.id),
        };
    };
    let agent_alias = agent_alias.to_string();
    let security = match SecurityPolicy::for_agent(config, &agent_alias) {
        Ok(s) => s,
        Err(e) => {
            return CronExecutionOutcome::Executed {
                success: false,
                output: format!("agent {agent_alias} risk profile: {e}"),
            };
        }
    };
    let span = zeroclaw_log::attribution_span!(job);
    Box::pin(execute_with_precondition(
        config,
        &security,
        &agent_alias,
        job,
        runtime,
        approved,
        capabilities,
        execution_admission,
    ))
    .instrument(span)
    .await
}

async fn execute_with_precondition(
    config: &Config,
    security: &SecurityPolicy,
    agent_alias: &str,
    job: &CronJob,
    runtime: Option<&dyn RuntimeAdapter>,
    approved: bool,
    capabilities: Option<&crate::composition::RuntimeCapabilities>,
    execution_admission: Option<AgentExecutionAdmission>,
) -> CronExecutionOutcome {
    if let Some(admission) = execution_admission.as_ref()
        && let Err(error) = admission.revalidate()
    {
        return CronExecutionOutcome::Executed {
            success: false,
            output: format!("cron target admission failed: {error}"),
        };
    }
    // The synthesized backup declaration overrides a colliding config.cron
    // entry, exactly as reconciliation and the receipt check do.
    if job.source == "declarative"
        && !(job.id == "__builtin_backup" && config.backup.schedule_cron.is_some())
        && let Some(hook) = config
            .cron
            .get(&job.id)
            .and_then(|decl| decl.pre_hook.as_ref())
    {
        match crate::precondition::evaluate(config, security, hook).await {
            crate::precondition::PreconditionOutcome::Proceed => {}
            crate::precondition::PreconditionOutcome::Skip(output) => {
                return CronExecutionOutcome::SkippedByPrecondition { output };
            }
            crate::precondition::PreconditionOutcome::Failed(output) => {
                return CronExecutionOutcome::PreconditionFailed { output };
            }
        }
    }
    let (success, output) = Box::pin(execute_job_with_retry(
        config,
        security,
        agent_alias,
        job,
        runtime,
        approved,
        capabilities,
        execution_admission,
    ))
    .await;
    CronExecutionOutcome::Executed { success, output }
}

fn cron_agent_run_policy(base: &SecurityPolicy, job: &CronJob) -> SecurityPolicy {
    let mut policy = base.clone();
    if !matches!(job.job_type, JobType::Agent) {
        return policy;
    }

    // By default, exclude scheduler mutation tools so unattended cron runs
    // cannot recursively schedule/modify/trigger jobs. When a job supplies an
    // explicit `allowed_tools` allowlist, only scheduler mutation tools that
    // are explicitly requested AND permitted by the owning agent's base policy
    // are opted back in; any unrequested scheduler mutation tools remain
    // excluded, and base-policy exclusions are never weakened.
    let explicit_allowed = job.allowed_tools.as_deref();
    let excluded = policy.excluded_tools.get_or_insert_with(Vec::new);
    for tool in CRON_AGENT_DEFAULT_EXCLUDED_TOOLS {
        let explicitly_requested =
            explicit_allowed.is_some_and(|list| list.iter().any(|name| name == tool));
        if explicitly_requested && base.is_tool_allowed(tool) {
            continue;
        }
        if !excluded.iter().any(|existing| existing == tool) {
            excluded.push((*tool).to_string());
        }
    }
    policy
}

fn cron_agent_session_path(target: &SessionTarget, run_session_id: &str) -> std::path::PathBuf {
    match target {
        SessionTarget::Main => std::path::PathBuf::from("main"),
        SessionTarget::Isolated => std::path::PathBuf::from(format!("cron-{run_session_id}")),
    }
}

async fn execute_job_with_retry(
    config: &Config,
    security: &SecurityPolicy,
    agent_alias: &str,
    job: &CronJob,
    runtime: Option<&dyn RuntimeAdapter>,
    approved: bool,
    capabilities: Option<&crate::composition::RuntimeCapabilities>,
    execution_admission: Option<AgentExecutionAdmission>,
) -> (bool, String) {
    if let Some(admission) = execution_admission.as_ref()
        && let Err(error) = admission.revalidate()
    {
        return (false, format!("cron target admission failed: {error}"));
    }
    let owned_runtime = if matches!(job.job_type, JobType::Shell) && runtime.is_none() {
        match crate::platform::create_runtime(&config.runtime) {
            Ok(runtime) => Some(runtime),
            Err(error) => return (false, format!("shell setup error: {error}")),
        }
    } else {
        None
    };
    let runtime = runtime.or(owned_runtime.as_deref());

    let mut last_output = String::new();
    let retries = config.reliability.scheduler_retries;
    let mut backoff_ms = config.reliability.provider_backoff_ms.max(200);

    for attempt in 0..=retries {
        if let Some(admission) = execution_admission.as_ref()
            && let Err(error) = admission.revalidate()
        {
            return (false, format!("cron target admission failed: {error}"));
        }
        let (success, output) = match job.job_type {
            JobType::Shell => {
                let Some(runtime) = runtime else {
                    return (
                        false,
                        "shell setup error: runtime missing for shell cron job".to_string(),
                    );
                };
                run_job_command_with_runtime(config, runtime, security, job, approved).await
            }
            JobType::Agent => {
                agent_job_turn(
                    config,
                    capabilities,
                    security,
                    agent_alias,
                    job,
                    execution_admission.clone(),
                )
                .await
            }
        };
        last_output = output;

        if success {
            return (true, last_output);
        }

        if last_output.starts_with("blocked by security policy:") {
            // Deterministic policy violations are not retryable.
            return (false, last_output);
        }

        if attempt < retries {
            let jitter_ms = u64::from(Utc::now().timestamp_subsec_millis() % 250);
            time::sleep(Duration::from_millis(backoff_ms + jitter_ms)).await;
            backoff_ms = (backoff_ms.saturating_mul(2)).min(30_000);
        }
    }

    (false, last_output)
}

/// Erase the recursive tool/agent future at the existing job boundary so its
/// `Send` proof does not grow with the scheduler or registered tool future.
fn agent_job_turn<'a>(
    config: &'a Config,
    capabilities: Option<&'a crate::composition::RuntimeCapabilities>,
    security: &'a SecurityPolicy,
    agent_alias: &'a str,
    job: &'a CronJob,
    execution_admission: Option<AgentExecutionAdmission>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = (bool, String)> + Send + 'a>> {
    Box::pin(run_agent_job_inner(
        config,
        capabilities,
        security,
        agent_alias,
        job,
        execution_admission,
    ))
}

/// Owns a scheduled claim through execution. Queued cancellation releases the
/// token; interrupted active work retains it until process restart because its
/// external effects may still be in flight. A failed release of a queued or
/// completed claim leaves the database lock eligible for later recovery.
struct ScheduledClaim {
    config: Arc<Config>,
    job: CronJob,
    token: Option<String>,
    execution_started: bool,
}

impl ScheduledClaim {
    fn release(&mut self) {
        let Some(token) = self.token.take() else {
            return;
        };
        if let Err(error) = release_job_for_token(&self.config, &self.job.id, &token) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(
                        ::serde_json::json!({"job_id": self.job.id, "error": error.to_string()})
                    ),
                "Cron job: failed to release scheduled claim"
            );
        }
        finish_agent_claim(&self.config, &self.job.id, &token);
    }
}

impl Drop for ScheduledClaim {
    fn drop(&mut self) {
        if self.execution_started {
            // Cancelling the async future does not prove that an external
            // effect or subprocess tree stopped. Keep the claim registered
            // until process restart rather than permit overlapping execution.
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"job_id": self.job.id})),
                "Cron job: interrupted execution retains claim until process restart"
            );
        } else {
            self.release();
        }
    }
}

fn claim_due_jobs(config: &Config, jobs: Vec<CronJob>) -> Vec<ScheduledClaim> {
    jobs.into_iter()
        .filter_map(|job| claim_due_job(config, job))
        .collect()
}

/// Claim one job using the same tokened guard as manual execution.
fn claim_due_job(config: &Config, job: CronJob) -> Option<ScheduledClaim> {
    match claim_scheduled_job_with_token(config, &job.id, Utc::now()) {
        Ok(Some(token)) => Some(ScheduledClaim {
            config: Arc::new(config.clone()),
            job,
            token: Some(token),
            execution_started: false,
        }),
        Ok(None) => {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({"job_id": job.id})),
                "Cron job already in flight; skipping duplicate launch"
            );
            None
        }
        Err(error) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(
                        ::serde_json::json!({"job_id": job.id, "error": error.to_string()})
                    ),
                "Cron job: failed to claim in-flight lock; skipping launch"
            );
            None
        }
    }
}

async fn process_due_jobs(
    config: &Config,
    jobs: Vec<ScheduledClaim>,
    component: &str,
    event_tx: &EventBroadcast,
    execution_selection: Option<AgentExecutionSelection>,
) {
    // Refresh scheduler health on every successful poll cycle, including idle cycles.
    crate::health::mark_component_ok(component);

    let max_concurrent = config.scheduler.max_concurrent.max(1);
    let mut in_flight =
        stream::iter(jobs.into_iter().filter_map(|job| {
            prepare_due_job(config, job, component, execution_selection.as_ref())
        }))
        .buffer_unordered(max_concurrent);

    while let Some((result, _execution_admission)) = in_flight.next().await {
        report_job_result(event_tx, result);
    }
}

/// Resolve a claimed job's owner, admission and security policy, and return
/// its run. A job that cannot be resolved is released and returns `None`.
/// The run owns everything it uses, so it can outlive the poll that claimed it.
fn prepare_due_job(
    config: &Config,
    claim: ScheduledClaim,
    component: &str,
    execution_selection: Option<&AgentExecutionSelection>,
) -> Option<
    impl std::future::Future<Output = ((String, bool, String), Option<AgentExecutionAdmission>)>
    + Send
    + use<>,
> {
    let job = &claim.job;
    // Selection already drops unowned jobs; this guards callers that
    // hand in jobs from elsewhere.
    if resolve_owning_agent(config, job).is_none() {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(super::store::ownership_refusal_attrs(config, job)),
            NO_OWNER_MESSAGE
        );
        return None;
    }
    let (agent_alias, execution_admission, execution_config) =
        match resolve_execution_target(config, job, execution_selection) {
            Ok(target) => target,
            Err(error) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(
                            ::serde_json::json!({"job_id": job.id, "error": error.to_string()})
                        ),
                    "Cron job: target admission failed"
                );
                return None;
            }
        };
    if let Some(token) = claim.token.as_deref()
        && !claimed_job_is_current(&execution_config, job, token)
    {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"job_id": job.id})),
            "Cron job: selected work no longer matches its admitted configuration"
        );
        return None;
    }
    let security = match SecurityPolicy::for_agent(&execution_config, &agent_alias) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"job_id": job.id, "agent": agent_alias, "error": format!("{}", e)})), "Cron job: failed to build SecurityPolicy for owning agent");
            return None;
        }
    };
    let config = execution_config;
    let component = component.to_owned();
    Some(async move {
        let mut claim = claim;
        claim.execution_started = true;
        let result = Box::pin(execute_and_persist_job(
            &config,
            security.as_ref(),
            &agent_alias,
            &claim.job,
            &component,
            execution_admission.clone(),
            claim.token.as_deref(),
        ))
        .await;
        claim.execution_started = false;
        (result, execution_admission)
    })
}

/// Log a failed run, and broadcast its result to dashboard/SSE clients unless
/// it is a quiet `NO_REPLY`.
fn report_job_result(event_tx: &EventBroadcast, (job_id, success, output): (String, bool, String)) {
    if !success {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({"job_id": job_id, "output": output})),
            "Scheduler job '' failed: "
        );
    }
    // Broadcast cron result to dashboard/SSE clients unless quiet `NO_REPLY`.
    if let Some(tx) = event_tx
        && announce_delivery_decision(&output).should_deliver()
    {
        let _ = tx.send(serde_json::json!({
            "type": "cron_result",
            "job_id": job_id,
            "success": success,
            "output": output,
            "timestamp": chrono::Utc::now().to_rfc3339(),
        }));
    }
}

async fn execute_and_persist_job(
    config: &Config,
    security: &SecurityPolicy,
    agent_alias: &str,
    job: &CronJob,
    component: &str,
    execution_admission: Option<AgentExecutionAdmission>,
    claim_token: Option<&str>,
) -> (String, bool, String) {
    if let Some(admission) = execution_admission.as_ref()
        && let Err(error) = admission.revalidate()
    {
        return (
            job.id.clone(),
            false,
            format!("cron target admission failed: {error}"),
        );
    }
    crate::health::mark_component_ok(component);
    warn_if_high_frequency_agent_job(job);

    let effective_config = execution_admission
        .as_ref()
        .map(|admission| admission.config().as_ref().clone())
        .unwrap_or_else(|| config.clone());

    if let Some(token) = claim_token
        && !claimed_job_is_current(&effective_config, job, token)
    {
        return (
            job.id.clone(),
            false,
            crate::i18n::get_required_cli_string_with_args(
                "cron-stale-selection",
                &[("id", &job.id)],
            ),
        );
    }
    let started_at = Utc::now();
    let span = zeroclaw_log::attribution_span!(job);
    let execution = Box::pin(execute_with_precondition(
        &effective_config,
        security,
        agent_alias,
        job,
        None,
        false,
        None,
        execution_admission.clone(),
    ))
    .instrument(span)
    .await;
    let finished_at = Utc::now();
    let output = match &execution {
        CronExecutionOutcome::Executed { output, .. }
        | CronExecutionOutcome::SkippedByPrecondition { output }
        | CronExecutionOutcome::PreconditionFailed { output } => output.clone(),
    };
    let quiet = matches!(
        execution,
        CronExecutionOutcome::SkippedByPrecondition { .. }
    );
    let success = Box::pin(persist_execution_result(
        &effective_config,
        job,
        agent_alias,
        execution,
        started_at,
        finished_at,
    ))
    .await;

    (
        job.id.clone(),
        success,
        if quiet { "NO_REPLY".into() } else { output },
    )
}

fn agent_job_error_message(error: &anyhow::Error) -> String {
    crate::agent::terminal_completion_error_message(error, None)
        .unwrap_or_else(|| crate::i18n::get_required_cli_string("cron-agent-job-failed"))
}

/// Compatibility adapter: the turn runs through [`crate::agent::run`], and the
/// isolated-session purge opens memory through the config-backed source.
///
/// Both entry points return the inner future rather than adding an `async fn`
/// layer: the job future already sits at the auto-trait recursion limit where
/// the scheduler spawns it.
#[cfg(test)]
fn run_agent_job<'a>(
    config: &'a Config,
    security: &'a SecurityPolicy,
    agent_alias: &'a str,
    job: &'a CronJob,
    execution_admission: Option<AgentExecutionAdmission>,
) -> impl std::future::Future<Output = (bool, String)> + 'a {
    run_agent_job_inner(
        config,
        None,
        security,
        agent_alias,
        job,
        execution_admission,
    )
}

/// Run an agent job with supplied capabilities: the turn and the
/// isolated-session purge both obtain their provider and memory from
/// `capabilities`.
pub async fn run_agent_job_with_capabilities(
    config: &Config,
    capabilities: &crate::composition::RuntimeCapabilities,
    security: &SecurityPolicy,
    agent_alias: &str,
    job: &CronJob,
) -> (bool, String) {
    let unavailable = || {
        (
            false,
            crate::i18n::get_required_cli_string_with_args(
                "cron-manual-unavailable",
                &[("id", &job.id)],
            ),
        )
    };
    let Some(mut claim) = claim_due_jobs(config, vec![job.clone()]).pop() else {
        return unavailable();
    };
    if claim.job.job_type != JobType::Agent
        || claim
            .token
            .as_deref()
            .is_none_or(|token| !claimed_job_is_current(config, &claim.job, token))
        || resolve_owning_agent(config, &claim.job) != Some(agent_alias)
    {
        return unavailable();
    }
    claim.execution_started = true;
    let result = execute_with_precondition(
        config,
        security,
        agent_alias,
        &claim.job,
        None,
        false,
        Some(capabilities),
        None,
    )
    .await;
    claim.execution_started = false;
    result.into_compatibility_result()
}

async fn run_agent_job_inner(
    config: &Config,
    capabilities: Option<&crate::composition::RuntimeCapabilities>,
    security: &SecurityPolicy,
    agent_alias: &str,
    job: &CronJob,
    execution_admission: Option<AgentExecutionAdmission>,
) -> (bool, String) {
    if !security.can_act() {
        return (
            false,
            "blocked by security policy: autonomy is read-only".to_string(),
        );
    }

    if security.is_rate_limited() {
        return (
            false,
            "blocked by security policy: rate limit exceeded".to_string(),
        );
    }

    if !security.record_action() {
        return (
            false,
            "blocked by security policy: action budget exhausted".to_string(),
        );
    }
    let name = job.name.clone().unwrap_or_else(|| "cron-job".to_string());
    let prompt = job.prompt.clone().unwrap_or_default();

    let prefixed_prompt = format!("[cron:{} {name}] {prompt}", job.id);
    let model_override = job.model.clone();

    // Assign a unique run ID for tracing. Isolated jobs also use it in the
    // session path so failed-run memory purge stays scoped per execution.
    // Main-target jobs reuse the stable `main` session path documented in
    // `session_target`.
    let run_session_id = uuid::Uuid::new_v4().to_string();
    let session_path = cron_agent_session_path(&job.session_target, &run_session_id);

    let subagent_span = zeroclaw_log::info_span!(
        "subagent",
        category = "cron",
        agent_alias = %agent_alias,
        cron_job_id = %job.id,
        run_id = %run_session_id,
        spawn_site = "cron",
    );

    let run_security = cron_agent_run_policy(security, job);
    let run_overrides = crate::agent::loop_::AgentRunOverrides {
        security: Some(Arc::new(run_security)),
        memory: None,
        is_subagent: false,
        // `uses_memory = false` fully opts the job out of the engine's
        // memory-context injection (stateless digest jobs)...
        suppress_memory_inject: !job.uses_memory,
        suppress_memory_auto_save: true,
        // ...and makes the run memory-free end to end: the loop binds a
        // `NoneMemory` backend and drops the persistent memory tools, so a
        // `uses_memory = false` job can neither recall/store through a real
        // backend nor reach one via advertised memory tools
        memory_free: !job.uses_memory,
        // Cron runs are short-lived and one-shot — no cross-turn reuse
        // contract, so the per-call `connect_all` path inside
        // `agent::run` is the correct choice. The daemon heartbeat
        // worker is the only `mcp_registry` supplier.
        mcp_registry: None,
        execution_admission,
        // Initiating principal, resolved from the job's stored config at
        // dispatch and immutable for the turn's lifetime.
        internal_principal: Some(zeroclaw_api::ingress::InternalPrincipal::Cron {
            job_id: job.id.clone(),
            job_name: job.name.clone(),
        }),
        // A `[[cron]]` job runs a prompt, not a SOP step. SOP cron triggers
        // are a separate surface driven by the SOP maintenance tick.
        sop_step_scope: None,
        ..crate::agent::loop_::AgentRunOverrides::default()
    };
    let temperature = config
        .model_provider_for_agent(agent_alias)
        .and_then(|e| e.temperature);
    let run_result = match job.session_target {
        SessionTarget::Main | SessionTarget::Isolated => match capabilities {
            Some(capabilities) => {
                Box::pin(
                    crate::agent::run_with_capabilities(
                        config.clone(),
                        capabilities.clone(),
                        None,
                        agent_alias,
                        Some(prefixed_prompt),
                        None,
                        model_override,
                        temperature,
                        vec![],
                        false,
                        Some(session_path.clone()),
                        job.allowed_tools.clone(),
                        zeroclaw_api::ingress::TurnOrigin::Cron,
                        run_overrides,
                    )
                    .instrument(subagent_span),
                )
                .await
            }
            None => {
                Box::pin(
                    crate::agent::run(
                        config.clone(),
                        agent_alias,
                        Some(prefixed_prompt),
                        None,
                        model_override,
                        temperature,
                        vec![],
                        false,
                        Some(session_path.clone()),
                        job.allowed_tools.clone(),
                        zeroclaw_api::ingress::TurnOrigin::Cron,
                        run_overrides,
                    )
                    .instrument(subagent_span),
                )
                .await
            }
        },
    };

    match run_result {
        Ok(response) => (
            true,
            if response.trim().is_empty() {
                "agent job executed".to_string()
            } else {
                response
            },
        ),
        Err(e) => {
            let mut error_attributes = ::serde_json::json!({
                "job_id": job.id,
                "agent_alias": agent_alias,
            });
            if let Some(exceeded) = crate::agent::context_window_exceeded_from_error(&e) {
                error_attributes["error_kind"] = "context_window_exceeded".into();
                error_attributes["estimated_tokens"] = exceeded.estimated_tokens.into();
                error_attributes["model_context_window"] = exceeded.model_context_window.into();
                error_attributes["raw_estimated_tokens"] = exceeded.raw_estimated_tokens.into();
                error_attributes["system_tokens"] = exceeded.system_tokens.into();
                error_attributes["tool_schema_tokens"] = exceeded.tool_schema_tokens.into();
                error_attributes["provider_attempted"] = false.into();
            } else {
                error_attributes["error_kind"] = "agent_error".into();
                error_attributes["error_bytes"] = e.to_string().len().into();
            }
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_category(::zeroclaw_log::EventCategory::Cron)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(error_attributes),
                "cron_agent_job_failed"
            );
            if matches!(job.session_target, SessionTarget::Isolated) {
                let mem_session_key = zeroclaw_api::session_keys::sanitize_session_key(&format!(
                    "cli:{}",
                    session_path.display()
                ));
                let memory = match capabilities {
                    Some(capabilities) => capabilities.agent_memory(config, agent_alias).await,
                    None => {
                        crate::composition::RuntimeCapabilities::config_backed_unobserved()
                            .agent_memory(config, agent_alias)
                            .await
                    }
                };
                if let Ok(mem) = memory {
                    let _ = mem.purge_session(&mem_session_key).await;
                }
            }
            (false, agent_job_error_message(&e))
        }
    }
}

async fn persist_execution_result(
    config: &Config,
    job: &CronJob,
    executing_agent: &str,
    execution: CronExecutionOutcome,
    started_at: DateTime<Utc>,
    finished_at: DateTime<Utc>,
) -> bool {
    let duration_ms = (finished_at - started_at).num_milliseconds();
    let outcome = classify_execution(config, job, execution, CronDeliveryContext::Scheduled).await;

    let action = if is_one_shot_auto_delete(job) && outcome.success && outcome.execution == "ok" {
        RunCompletionAction::Delete
    } else if matches!(job.schedule, Schedule::At { .. }) {
        RunCompletionAction::Disable
    } else {
        RunCompletionAction::Reschedule
    };

    let job_state_at = Utc::now();
    let run_principal = zeroclaw_api::ingress::InternalPrincipal::Cron {
        job_id: job.id.clone(),
        job_name: job.name.clone(),
    };
    if let Err(e) = persist_run_result(
        config,
        job,
        started_at,
        finished_at,
        job_state_at,
        &outcome.status,
        crate::store::RunOutcomes {
            execution: outcome.execution,
            delivery: outcome.delivery.as_str(),
            // No conversation binding exists yet; every run records the
            // explicit absence rather than an empty guess.
            persistence: "not_bound",
        },
        // Immutable provenance from the same job snapshot the run was
        // dispatched with: what a later rename can no longer rewrite.
        crate::store::RunProvenance {
            principal: Some(&run_principal),
            // The RESOLVED alias the run executed under — a migrated row's
            // empty `agent_alias` falls back to config ownership at
            // execution, and the record must report that same identity.
            executing_agent: Some(executing_agent),
            job_source: Some(&job.source),
        },
        Some(&outcome.output),
        duration_ms,
        action,
    ) {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({"e": e.to_string()})),
            "Failed to persist scheduler run result: "
        );

        if action == RunCompletionAction::Delete {
            // Best-effort fallback for the legacy behavior: a successful
            // auto-delete one-shot should not be picked up again if the
            // combined history+state transaction fails while inserting or
            // pruning the run row.
            if let Err(disable_err) = persist_run_completion_state(
                config,
                job,
                job_state_at,
                &outcome.status,
                Some(&outcome.output),
                RunCompletionAction::Disable,
            ) {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"disable_err": disable_err.to_string()})),
                    "Failed to disable one-shot cron job after history persistence failure: "
                );
            }
        } else {
            // For recurring jobs and non-delete one-shots, keep the scheduler
            // moving even if run-history persistence fails.
            if let Err(state_err) = persist_run_completion_state(
                config,
                job,
                job_state_at,
                &outcome.status,
                Some(&outcome.output),
                action,
            ) {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"state_err": state_err.to_string()})),
                    "Failed to update cron job state after history persistence failure: "
                );
            }
        }
    }

    outcome.success
}

#[cfg(test)]
async fn persist_job_result(
    config: &Config,
    job: &CronJob,
    executing_agent: &str,
    success: bool,
    output: &str,
    started_at: DateTime<Utc>,
    finished_at: DateTime<Utc>,
) -> bool {
    persist_execution_result(
        config,
        job,
        executing_agent,
        CronExecutionOutcome::Executed {
            success,
            output: output.to_owned(),
        },
        started_at,
        finished_at,
    )
    .await
}

fn is_one_shot_auto_delete(job: &CronJob) -> bool {
    job.delete_after_run && matches!(job.schedule, Schedule::At { .. })
}

fn is_high_frequency_agent_job(job: &CronJob) -> bool {
    if !matches!(job.job_type, JobType::Agent) {
        return false;
    }
    match &job.schedule {
        Schedule::Every { every_ms } => *every_ms < 5 * 60 * 1000,
        Schedule::Cron { .. } => {
            let now = Utc::now();
            next_run_for_schedule(&job.schedule, now)
                .and_then(|a| next_run_for_schedule(&job.schedule, a).map(|b| (a, b)))
                .map(|(a, b)| (b - a).num_minutes() < 5)
                .unwrap_or(false)
        }
        Schedule::At { .. } => false,
    }
}

fn warn_if_high_frequency_agent_job(job: &CronJob) {
    if is_high_frequency_agent_job(job) {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
            &format!(
                "Cron agent job '{}' is scheduled more frequently than every 5 minutes",
                job.id
            )
        );
    }
}

async fn deliver_if_configured(
    config: &Config,
    job: &CronJob,
    output: &str,
) -> Result<DeliveryDisposition> {
    let delivery: &DeliveryConfig = &job.delivery;
    if !delivery.mode.eq_ignore_ascii_case("announce") {
        return Ok(DeliveryDisposition::NotRequired);
    }

    if !announce_delivery_decision(output).should_deliver() {
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Success)
                .with_attrs(::serde_json::json!({"job_id": job.id})),
            "Cron job returned NO_REPLY sentinel — skipping delivery"
        );
        return Ok(DeliveryDisposition::Skipped);
    }

    let channel = delivery.channel.as_deref().ok_or_else(|| {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"field": "channel"})),
            "cron delivery announce refused: required field missing"
        );
        anyhow::Error::msg("delivery.channel is required for announce mode")
    })?;
    let target = delivery.to.as_deref().ok_or_else(|| {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"field": "to"})),
            "cron delivery announce refused: required field missing"
        );
        anyhow::Error::msg("delivery.to is required for announce mode")
    })?;

    deliver_announcement(
        config,
        channel,
        target,
        delivery.thread_id.as_deref(),
        output,
    )
    .await
    .map(|()| DeliveryDisposition::Delivered)
}

// Keep the public scheduler paths for existing embedders.
pub use crate::announcement::{DeliveryFn, deliver_announcement, register_delivery_fn};

async fn run_job_command_with_runtime(
    config: &Config,
    runtime: &dyn RuntimeAdapter,
    security: &SecurityPolicy,
    job: &CronJob,
    approved: bool,
) -> (bool, String) {
    run_job_command_with_runtime_and_timeout(
        config,
        runtime,
        security,
        job,
        approved,
        Duration::from_secs(SHELL_JOB_TIMEOUT_SECS),
    )
    .await
}

async fn run_job_command_with_runtime_and_timeout(
    config: &Config,
    runtime: &dyn RuntimeAdapter,
    security: &SecurityPolicy,
    job: &CronJob,
    approved: bool,
    timeout: Duration,
) -> (bool, String) {
    if !security.can_act() {
        return (
            false,
            "blocked by security policy: autonomy is read-only".to_string(),
        );
    }

    if security.is_rate_limited() {
        return (
            false,
            "blocked by security policy: rate limit exceeded".to_string(),
        );
    }

    // Unified command validation: allowlist + risk + path checks in one call.
    // Jobs created via the validated helpers were already checked at creation
    // time, but we re-validate at execution time to catch policy changes and
    // manually-edited job stores.
    let shell = match crate::cron::validate_shell_command_for_run(
        runtime,
        security,
        &job.command,
        approved,
    ) {
        Ok(shell) => shell,
        Err(error) => return (false, error.to_string()),
    };

    if let Some(path) = security.forbidden_path_argument_in(&job.command, shell) {
        return (
            false,
            format!("blocked by security policy: forbidden path argument: {path}"),
        );
    }

    if !security.record_action() {
        return (
            false,
            "blocked by security policy: action budget exhausted".to_string(),
        );
    }

    // `job.shell_output_format` is already the canonical value by the time
    // it reaches here: due_jobs()/all_overdue_jobs() resolve declarative jobs
    // from config and leave imperative jobs on their stored field (see
    // resolve_declarative_shell_output_format in store.rs). Re-deriving it
    // here from `config.cron.get(&job.id)` without checking `job.source`
    // would let an unrelated same-ID declarative config entry silently
    // override an imperative job's stored format.
    let output_format = &job.shell_output_format;

    let mut command = match runtime.build_shell_command(&job.command, &config.data_dir) {
        Ok(command) => command,
        Err(error) => return (false, format!("shell setup error: {error}")),
    };
    if let Err(reason) = security.confirm_built_shell(shell, command.as_std().get_program()) {
        return (false, format!("blocked by security policy: {reason}"));
    }

    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return (false, format!("spawn error: {error}")),
    };

    match time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => {
            let stdout = zeroclaw_infra::shell_output::decode_shell_output(&output.stdout);
            let stderr = zeroclaw_infra::shell_output::decode_shell_output(&output.stderr);
            let combined = match output_format {
                // Raw mode on success returns bare stdout, by design — the
                // point is to hand back exactly what a direct shell run
                // would print on stdout, with no wrapper. stderr on a
                // successful exit is intentionally dropped, not lost by
                // accident; a failing exit still gets the full wrapped
                // status/stdout/stderr envelope below for diagnosis.
                CronShellOutputFormat::Raw if output.status.success() => stdout.trim().to_string(),
                _ => format!(
                    "status={}\nstdout:\n{}\nstderr:\n{}",
                    output.status,
                    stdout.trim(),
                    stderr.trim()
                ),
            };
            (output.status.success(), combined)
        }
        Ok(Err(e)) => (false, format!("spawn error: {e}")),
        Err(_) => (
            false,
            format!("job timed out after {}s", timeout.as_secs_f64()),
        ),
    }
}

#[cfg(test)]
async fn run_job_command(
    config: &Config,
    security: &SecurityPolicy,
    job: &CronJob,
) -> (bool, String) {
    let runtime = match crate::platform::create_runtime(&config.runtime) {
        Ok(runtime) => runtime,
        Err(error) => return (false, format!("shell setup error: {error}")),
    };
    run_job_command_with_runtime(config, runtime.as_ref(), security, job, false).await
}

#[cfg(all(test, not(target_os = "windows")))]
async fn run_job_command_with_timeout(
    config: &Config,
    security: &SecurityPolicy,
    job: &CronJob,
    timeout: Duration,
) -> (bool, String) {
    let runtime = match crate::platform::create_runtime(&config.runtime) {
        Ok(runtime) => runtime,
        Err(error) => return (false, format!("shell setup error: {error}")),
    };
    run_job_command_with_runtime_and_timeout(
        config,
        runtime.as_ref(),
        security,
        job,
        false,
        timeout,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cron::{self, DeliveryConfig, claim_job, due_jobs, release_job};

    async fn process_due_jobs(
        config: &Config,
        jobs: Vec<CronJob>,
        component: &str,
        event_tx: &EventBroadcast,
        selection: Option<AgentExecutionSelection>,
    ) {
        let jobs = jobs
            .into_iter()
            .map(|job| ScheduledClaim {
                config: Arc::new(config.clone()),
                job,
                token: None,
                execution_started: false,
            })
            .collect();
        super::process_due_jobs(config, jobs, component, event_tx, selection).await;
    }

    use crate::security::SecurityPolicy;
    use chrono::{Duration as ChronoDuration, Utc};
    use tempfile::TempDir;
    use zeroclaw_config::schema::{Config, CronJobDecl, CronScheduleDecl, RuntimeKind};

    const TEST_AGENT: &str = "test-agent";

    fn build_configured_shell_command(
        config: &Config,
        command: &str,
        workspace_dir: &std::path::Path,
    ) -> anyhow::Result<tokio::process::Command> {
        let runtime = crate::platform::create_runtime(&config.runtime)?;
        runtime.build_shell_command(command, workspace_dir)
    }

    #[test]
    fn is_no_reply_sentinel_matches_bare_form_case_insensitively() {
        assert!(is_no_reply_sentinel("NO_REPLY"));
        assert!(is_no_reply_sentinel("no_reply"));
        assert!(is_no_reply_sentinel("No_Reply"));
        // Trim tolerance.
        assert!(is_no_reply_sentinel("  NO_REPLY  "));
        assert!(is_no_reply_sentinel("\nNO_REPLY\n"));
    }

    #[test]
    fn is_no_reply_sentinel_matches_quiet_info_and_legacy_prefixes() {
        // Legacy form is documented as "treated as INFO".
        assert!(is_no_reply_sentinel("NO_REPLY: nothing to report"));
        assert!(is_no_reply_sentinel("  NO_REPLY: trimmed  "));
        // Explicit informational kind.
        assert!(is_no_reply_sentinel("NO_REPLY[INFO]: all healthy"));
        assert!(is_no_reply_sentinel("no_reply[info]: all healthy"));
        // Bracket whitespace tolerance.
        assert!(is_no_reply_sentinel("NO_REPLY[ info ]: spaced"));
    }

    #[test]
    fn is_no_reply_sentinel_does_not_suppress_failure_or_refusal_kinds() {
        // REFUSE / FAIL carry operator-visible meaning. In the cron/heartbeat
        // announce context there is no reaction side-channel, so suppressing
        // them would silently drop a failure/refusal the operator must see
        // review feedback).
        assert!(!is_no_reply_sentinel(
            "NO_REPLY[FAIL]: database check timed out"
        ));
        assert!(!is_no_reply_sentinel("no_reply[fail]: timed out"));
        assert!(!is_no_reply_sentinel(
            "NO_REPLY[REFUSE]: policy prevented the check"
        ));
        assert!(!is_no_reply_sentinel("no_reply[refuse]: blocked"));
        // Unknown/future kinds are conservatively delivered, not suppressed.
        assert!(!is_no_reply_sentinel("NO_REPLY[WARN]: disk at 90%"));
        // Malformed kinded form with no closing bracket is delivered.
        assert!(!is_no_reply_sentinel("NO_REPLY[INFO without close"));
    }

    #[test]
    fn is_no_reply_sentinel_rejects_real_content() {
        assert!(!is_no_reply_sentinel(""));
        assert!(!is_no_reply_sentinel("   "));
        assert!(!is_no_reply_sentinel("All systems nominal"));
        // Sentinel-looking but not a sentinel: word embedded in real prose.
        assert!(!is_no_reply_sentinel(
            "The job returned NO_REPLY which means nothing happened"
        ));
        assert!(!is_no_reply_sentinel("NO_REPLYING is the status"));
    }

    async fn test_config(tmp: &TempDir) -> Config {
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        config.risk_profiles.insert(
            TEST_AGENT.to_string(),
            zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        config.runtime_profiles.insert(
            TEST_AGENT.to_string(),
            zeroclaw_config::schema::RuntimeProfileConfig::default(),
        );
        config.providers.models.openrouter.insert(
            TEST_AGENT.to_string(),
            zeroclaw_config::schema::OpenRouterModelProviderConfig::default(),
        );
        config.agents.insert(
            TEST_AGENT.to_string(),
            zeroclaw_config::schema::AliasedAgentConfig {
                model_provider: format!("openrouter.{TEST_AGENT}").into(),
                risk_profile: TEST_AGENT.into(),
                runtime_profile: TEST_AGENT.into(),
                ..Default::default()
            },
        );
        tokio::fs::create_dir_all(&config.data_dir).await.unwrap();
        config
    }

    fn test_security(config: &Config) -> SecurityPolicy {
        SecurityPolicy::for_agent(config, TEST_AGENT).expect("test-agent has resolvable profiles")
    }

    fn test_job(command: &str) -> CronJob {
        CronJob {
            id: "test-job".into(),
            expression: "* * * * *".into(),
            schedule: crate::cron::Schedule::Cron {
                expr: "* * * * *".into(),
                tz: None,
            },
            command: command.into(),
            prompt: None,
            name: None,
            job_type: JobType::Shell,
            session_target: SessionTarget::Isolated,
            model: None,
            agent_alias: TEST_AGENT.into(),
            enabled: true,
            delivery: DeliveryConfig::default(),
            delete_after_run: false,
            allowed_tools: None,
            uses_memory: true,
            source: "imperative".into(),
            shell_output_format: CronShellOutputFormat::default(),
            created_at: Utc::now(),
            next_run: Utc::now(),
            last_run: None,
            last_status: None,
            last_output: None,
        }
    }

    #[test]
    fn cron_agent_run_policy_uses_scheduler_workspace() {
        let workspace = std::path::PathBuf::from("/tmp/zeroclaw-cron-agent-workspace");
        let security = SecurityPolicy {
            workspace_dir: workspace.clone(),
            ..SecurityPolicy::default()
        };
        let mut job = test_job("");
        job.job_type = JobType::Agent;

        let policy = cron_agent_run_policy(&security, &job);

        assert_eq!(policy.workspace_dir, workspace);
    }

    struct PowerShellProbeRuntime {
        build_calls: std::sync::atomic::AtomicUsize,
    }

    impl PowerShellProbeRuntime {
        fn new() -> Self {
            Self {
                build_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl RuntimeAdapter for PowerShellProbeRuntime {
        fn name(&self) -> &str {
            "powershell-probe"
        }

        fn has_filesystem_access(&self) -> bool {
            true
        }

        fn storage_path(&self) -> std::path::PathBuf {
            std::env::temp_dir()
        }

        fn supports_long_running(&self) -> bool {
            true
        }

        fn shell_dialect(&self) -> zeroclaw_api::runtime_traits::ShellDialect {
            zeroclaw_api::runtime_traits::ShellDialect::PowerShell
        }

        fn build_shell_command(
            &self,
            _command: &str,
            workspace_dir: &std::path::Path,
        ) -> anyhow::Result<tokio::process::Command> {
            self.build_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

            #[cfg(target_os = "windows")]
            let mut command = {
                let mut command = tokio::process::Command::new("cmd");
                command.args(["/C", "echo", "same-runtime"]);
                command
            };

            #[cfg(not(target_os = "windows"))]
            let mut command = {
                let mut command = tokio::process::Command::new("printf");
                command.arg("same-runtime");
                command
            };

            command.current_dir(workspace_dir);
            Ok(command)
        }
    }

    #[tokio::test]
    async fn cron_shell_validation_and_execution_share_runtime_adapter() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let security = SecurityPolicy {
            autonomy: zeroclaw_config::policy::AutonomyLevel::Full,
            workspace_dir: config.data_dir.clone(),
            allowed_commands: vec!["*".into()],
            block_high_risk_commands: true,
            ..SecurityPolicy::default()
        };
        let runtime = PowerShellProbeRuntime::new();

        let safe_job = test_job("Write-Output \"quoted safe value\" | Select-Object -First 1");
        let (success, output) =
            run_job_command_with_runtime(&config, &runtime, &security, &safe_job, false).await;
        assert!(success, "{output}");
        assert!(output.contains("same-runtime"), "{output}");
        assert_eq!(
            runtime
                .build_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );

        let dangerous_job = test_job("ac blocked.txt value");
        let (success, output) =
            run_job_command_with_runtime(&config, &runtime, &security, &dangerous_job, true).await;
        assert!(!success);
        assert!(output.contains("high-risk"), "{output}");
        assert_eq!(
            runtime
                .build_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "policy rejection must happen before the runtime builds a command"
        );
    }

    /// The run-time recheck reads a job in the grammar of the shell the
    /// runtime will run it with, and refuses it when the runtime built
    /// another shell instead, before anything is spawned.
    #[cfg(unix)]
    #[tokio::test]
    async fn cron_recheck_runs_a_bash_read_only_in_bash() {
        use zeroclaw_kernel::tools::shell::shell_grammar_test_support::{
            BASH_ONLY_HEREDOC, MispredictingRuntime, RAN_OUTSIDE_BASH, host_bash,
            host_shell_other_than_bash, wildcard_policy,
        };
        let (Some(bash), Some(other)) = (host_bash(), host_shell_other_than_bash()) else {
            eprintln!("skipping: needs bash and another POSIX shell");
            return;
        };
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let security = wildcard_policy(&config.data_dir);
        let job = test_job(BASH_ONLY_HEREDOC);

        let runtime = MispredictingRuntime::new(bash.clone(), bash.clone());
        let (success, output) =
            run_job_command_with_runtime(&config, &runtime, &security, &job, false).await;
        assert!(success, "{output}");
        assert!(output.contains("heredoc body"), "{output}");
        assert!(!output.contains(RAN_OUTSIDE_BASH), "{output}");

        let runtime = MispredictingRuntime::new(bash, other);
        let (success, output) =
            run_job_command_with_runtime(&config, &runtime, &security, &job, false).await;
        assert!(!success, "{output}");
        assert!(output.contains("checked as a bash command"), "{output}");
        assert!(!output.contains(RAN_OUTSIDE_BASH), "{output}");
        assert_eq!(runtime.builds(), 1);
    }

    /// A job is written in the grammar every POSIX shell shares, even where
    /// the scheduler would run it in bash: the shell that runs it is decided
    /// when it runs.
    #[cfg(unix)]
    #[tokio::test]
    async fn cron_jobs_are_written_in_the_portable_grammar() {
        use zeroclaw_kernel::tools::shell::shell_grammar_test_support::{
            BASH_ONLY_HEREDOC, MispredictingRuntime, host_bash, wildcard_policy,
        };
        let Some(bash) = host_bash() else {
            eprintln!("skipping: no bash on this host");
            return;
        };
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let security = wildcard_policy(&config.data_dir);
        let runtime = MispredictingRuntime::new(bash.clone(), bash);
        assert!(
            crate::cron::validate_shell_command_with_security(
                &runtime,
                &security,
                BASH_ONLY_HEREDOC,
                false
            )
            .is_err()
        );
        assert!(
            crate::cron::validate_shell_command_for_run(
                &runtime,
                &security,
                BASH_ONLY_HEREDOC,
                false
            )
            .is_ok()
        );
        assert_eq!(runtime.builds(), 0);
    }

    fn unique_component(prefix: &str) -> String {
        format!("{prefix}-{}", uuid::Uuid::new_v4())
    }

    fn agent_job_with_schedule(schedule: crate::cron::Schedule) -> CronJob {
        CronJob {
            job_type: JobType::Agent,
            schedule,
            ..test_job("echo test")
        }
    }

    #[test]
    fn high_frequency_daily_cron_is_not_flagged() {
        // `0 6 * * *` fires once per day — must never warn regardless of when the check runs
        let job = agent_job_with_schedule(crate::cron::Schedule::Cron {
            expr: "0 6 * * *".into(),
            tz: Some("America/Chicago".into()),
        });
        assert!(!is_high_frequency_agent_job(&job));
    }

    #[test]
    fn high_frequency_every_4min_cron_is_flagged() {
        let job = agent_job_with_schedule(crate::cron::Schedule::Cron {
            expr: "*/4 * * * *".into(),
            tz: None,
        });
        assert!(is_high_frequency_agent_job(&job));
    }

    #[test]
    fn high_frequency_every_5min_cron_is_not_flagged() {
        // Exactly 5 minutes is acceptable (threshold is strictly less than 5)
        let job = agent_job_with_schedule(crate::cron::Schedule::Cron {
            expr: "*/5 * * * *".into(),
            tz: None,
        });
        assert!(!is_high_frequency_agent_job(&job));
    }

    #[test]
    fn high_frequency_every_interval_below_threshold_is_flagged() {
        let job = agent_job_with_schedule(crate::cron::Schedule::Every {
            every_ms: 4 * 60 * 1000, // 4 minutes
        });
        assert!(is_high_frequency_agent_job(&job));
    }

    #[test]
    fn high_frequency_every_interval_at_threshold_is_not_flagged() {
        let job = agent_job_with_schedule(crate::cron::Schedule::Every {
            every_ms: 5 * 60 * 1000, // exactly 5 minutes
        });
        assert!(!is_high_frequency_agent_job(&job));
    }

    #[test]
    fn high_frequency_shell_job_is_never_flagged() {
        // Shell jobs are exempt regardless of frequency
        let job = CronJob {
            job_type: JobType::Shell,
            schedule: crate::cron::Schedule::Every {
                every_ms: 60 * 1000, // 1 minute
            },
            ..test_job("echo test")
        };
        assert!(!is_high_frequency_agent_job(&job));
    }

    #[test]
    fn cron_agent_session_path_main_is_stable() {
        assert_eq!(
            cron_agent_session_path(&SessionTarget::Main, "ignored"),
            std::path::PathBuf::from("main")
        );
        assert_eq!(
            cron_agent_session_path(&SessionTarget::Isolated, "abc").to_string_lossy(),
            "cron-abc"
        );
    }

    #[test]
    fn cron_agent_run_policy_excludes_scheduler_mutation_tools_by_default() {
        let security = SecurityPolicy::default();
        let mut job = test_job("");
        job.job_type = JobType::Agent;
        job.allowed_tools = None;

        let policy = cron_agent_run_policy(&security, &job);

        for tool in [
            "cron_add",
            "cron_update",
            "cron_remove",
            "cron_run",
            "schedule",
        ] {
            assert!(
                !policy.is_tool_allowed(tool),
                "{tool} must be excluded from default cron agent runs"
            );
        }
        assert!(
            policy.is_tool_allowed("http_request"),
            "non-scheduler tools remain available when the base policy is unrestricted"
        );
    }

    #[test]
    fn cron_agent_run_policy_respects_explicit_allowed_tools() {
        let security = SecurityPolicy::default();
        let mut job = test_job("");
        job.job_type = JobType::Agent;
        job.allowed_tools = Some(vec!["cron_add".into()]);

        let policy = cron_agent_run_policy(&security, &job);

        assert!(
            policy.is_tool_allowed("cron_add"),
            "explicit cron job allowed_tools should remain the override for intentional scheduler automation"
        );
        assert!(
            !policy.is_tool_allowed("schedule"),
            "unrequested scheduler mutation tools must stay excluded even when allowed_tools is set"
        );
    }

    #[test]
    fn cron_agent_run_policy_keeps_scheduler_tools_excluded_when_unrequested_or_base_denied() {
        let security = SecurityPolicy {
            excluded_tools: Some(vec!["cron_add".into()]),
            ..SecurityPolicy::default()
        };
        let mut job = test_job("");
        job.job_type = JobType::Agent;
        job.allowed_tools = Some(vec!["file_read".into(), "cron_add".into()]);

        let policy = cron_agent_run_policy(&security, &job);
        assert!(
            !policy.is_tool_allowed("cron_add"),
            "base-policy excluded scheduler tool must not be re-enabled by job allowed_tools"
        );
        assert!(
            !policy.is_tool_allowed("cron_run"),
            "unrequested scheduler mutation tool must remain excluded"
        );
        assert!(policy.is_tool_allowed("file_read"));
    }

    #[test]
    fn cron_agent_default_excluded_tools_are_inventoried() {
        let missing: Vec<&str> = CRON_AGENT_DEFAULT_EXCLUDED_TOOLS
            .iter()
            .copied()
            .filter(|name| !zeroclaw_tools::inventory::is_builtin_tool_name(name))
            .collect();
        assert!(
            missing.is_empty(),
            "CRON_AGENT_DEFAULT_EXCLUDED_TOOLS names tools missing from the built-in inventory: {missing:?}"
        );
    }

    #[tokio::test]
    #[cfg(not(target_os = "windows"))]
    async fn run_job_command_success() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let job = test_job("echo scheduler-ok");
        let security = test_security(&config);

        let (success, output) = run_job_command(&config, &security, &job).await;
        assert!(success);
        assert!(output.contains("scheduler-ok"));
        assert!(output.contains("status=exit status: 0"));
    }

    #[tokio::test]
    #[cfg(not(target_os = "windows"))]
    async fn run_job_command_raw_output_success() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        // The store layer resolves shell_output_format before handing the job
        // to the scheduler (see resolve_declarative_shell_output_format), so
        // the job's own field is already canonical by the time it gets here.
        let mut job = test_job("echo raw-format-ok");
        job.shell_output_format = CronShellOutputFormat::Raw;
        let security = test_security(&config);

        let (success, output) = run_job_command(&config, &security, &job).await;
        assert!(success);
        // Raw output should be just the command's trimmed stdout, no wrapper.
        assert_eq!(output, "raw-format-ok");
        assert!(!output.contains("status="));
    }

    #[tokio::test]
    #[cfg(not(target_os = "windows"))]
    async fn run_job_command_raw_output_success_drops_stderr() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        // A zero-exit command that still writes to stderr (e.g. a tool's
        // progress/warning chatter) must not leak into raw-mode output.
        let mut job = test_job("echo raw-stdout-ok; echo raw-stderr-noise >&2");
        job.shell_output_format = CronShellOutputFormat::Raw;
        let security = test_security(&config);

        let (success, output) = run_job_command(&config, &security, &job).await;
        assert!(success);
        // Dropping stderr on a successful exit is intentional design, not
        // an oversight — see the comment at the call site.
        assert_eq!(output, "raw-stdout-ok");
        assert!(!output.contains("raw-stderr-noise"));
    }

    #[tokio::test]
    #[cfg(not(target_os = "windows"))]
    async fn run_job_command_raw_output_failure_still_uses_wrapped() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let mut job = test_job("ls definitely_missing_file_raw_test");
        job.shell_output_format = CronShellOutputFormat::Raw;
        let security = test_security(&config);

        let (success, output) = run_job_command(&config, &security, &job).await;
        assert!(!success);
        // On failure, raw mode should still include the wrapped format
        // so operators can diagnose the failure.
        assert!(output.contains("status=exit status:"));
        assert!(output.contains("definitely_missing_file_raw_test"));
    }

    #[tokio::test]
    #[cfg(not(target_os = "windows"))]
    async fn run_job_command_imperative_job_ignores_same_id_declarative_config_entry() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        // An unrelated declarative config entry happens to share the
        // imperative job's ID and asks for raw output. Execution must go by
        // the job's own (already-resolved) field, not re-derive from config
        // by ID match, or the imperative job's stored format gets silently
        // overridden.
        config.cron.insert(
            "test-job".into(),
            zeroclaw_config::schema::CronJobDecl {
                command: Some("echo collision-ok".into()),
                shell_output_format: CronShellOutputFormat::Raw,
                ..Default::default()
            },
        );
        let mut job = test_job("echo collision-ok");
        job.source = "imperative".into();
        job.shell_output_format = CronShellOutputFormat::Wrapped;
        let security = test_security(&config);

        let (success, output) = run_job_command(&config, &security, &job).await;
        assert!(success);
        assert!(
            output.contains("status="),
            "imperative job's own Wrapped format must win over a same-ID declarative config entry: {output}"
        );
    }

    #[tokio::test]
    async fn run_manual_job_persists_history_and_broadcasts() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .allowed_commands = vec!["echo".into()];
        let job = cron::add_shell_job_with_approval(
            &config,
            TEST_AGENT,
            Some("manual-run".into()),
            Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "echo rpc-manual-ok",
            None,
            true,
        )
        .expect("test job should be persisted");
        let (tx, mut rx) = tokio::sync::broadcast::channel(8);
        let event_tx = Some(tx);

        let result = run_manual_job(&config, &job, CronDeliveryContext::RpcManual, &event_tx).await;

        assert!(result.success);
        assert_eq!(result.status, "ok");
        assert!(result.output.contains("rpc-manual-ok"));

        let updated = cron::get_job(&config, &job.id).expect("job state should update");
        assert_eq!(updated.last_status.as_deref(), Some("ok"));
        assert!(
            updated
                .last_output
                .as_deref()
                .is_some_and(|output| output.contains("rpc-manual-ok"))
        );

        let runs = cron::list_runs(&config, &job.id, 10).expect("run history should list");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "ok");
        assert!(
            runs[0]
                .output
                .as_deref()
                .unwrap_or("")
                .contains("rpc-manual-ok")
        );

        let event = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("manual trigger should broadcast")
            .expect("broadcast channel should stay open");
        assert_eq!(event["type"], "cron_result");
        assert_eq!(event["job_id"], job.id);
        assert_eq!(event["success"], true);
        assert_eq!(event["manual"], true);
        assert!(
            event["output"]
                .as_str()
                .unwrap_or("")
                .contains("rpc-manual-ok")
        );
    }

    #[tokio::test]
    async fn run_manual_job_records_but_does_not_broadcast_a_quiet_result() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .allowed_commands = vec!["echo".into()];
        let mut job = cron::add_shell_job_with_approval(
            &config,
            TEST_AGENT,
            Some("manual-quiet".into()),
            Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "echo NO_REPLY",
            None,
            true,
        )
        .expect("test job should be persisted");
        job = cron::update_job(
            &config,
            &job.id,
            cron::CronJobPatch {
                shell_output_format: Some(CronShellOutputFormat::Raw),
                ..Default::default()
            },
        )
        .unwrap();
        let (tx, mut rx) = tokio::sync::broadcast::channel(8);
        let event_tx = Some(tx);

        run_manual_job(&config, &job, CronDeliveryContext::RpcManual, &event_tx).await;

        let runs = cron::list_runs(&config, &job.id, 10).expect("run history should list");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].output.as_deref(), Some("NO_REPLY"));
        assert!(
            matches!(
                rx.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ),
            "a quiet result must not be broadcast"
        );
    }

    #[tokio::test]
    #[cfg(not(target_os = "windows"))]
    async fn run_job_command_failure() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let job = test_job("ls definitely_missing_file_for_scheduler_test");
        let security = test_security(&config);

        let (success, output) = run_job_command(&config, &security, &job).await;
        assert!(!success);
        assert!(output.contains("definitely_missing_file_for_scheduler_test"));
        assert!(output.contains("status=exit status:"));
    }

    #[tokio::test]
    #[cfg(not(target_os = "windows"))]
    async fn run_job_command_times_out() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .allowed_commands = vec!["sleep".into()];
        let job = test_job("sleep 1");
        let security = test_security(&config);

        let (success, output) =
            run_job_command_with_timeout(&config, &security, &job, Duration::from_millis(50)).await;
        assert!(!success);
        assert!(output.contains("job timed out after"));
    }

    #[tokio::test]
    async fn run_job_command_blocks_disallowed_command() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .allowed_commands = vec!["echo".into()];
        let job = test_job("curl https://evil.example");
        let security = test_security(&config);

        let (success, output) = run_job_command(&config, &security, &job).await;
        assert!(!success);
        assert!(output.contains("blocked by security policy"));
        assert!(output.to_lowercase().contains("not allowed"));
    }

    #[tokio::test]
    async fn run_job_command_blocks_forbidden_path_argument() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .allowed_commands = vec!["cat".into()];
        let outside_path = absolute_path_outside_workspace();
        let job = test_job(&format!("cat {outside_path}"));
        let security = test_security(&config);

        let (success, output) = run_job_command(&config, &security, &job).await;
        assert!(!success);
        assert!(output.contains("blocked by security policy"));
        assert!(output.contains("forbidden path argument"));
        assert!(output.contains(outside_path));
    }

    #[tokio::test]
    async fn run_job_command_blocks_windows_relative_path_for_powershell() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .allowed_commands = vec!["cat".into()];
        let job = test_job("cat ..\\secret.txt");
        let security = test_security(&config);
        let runtime = crate::platform::NativeRuntime::with_shell("pwsh".into());

        let (success, output) =
            run_job_command_with_runtime(&config, &runtime, &security, &job, false).await;

        assert!(!success);
        assert!(output.contains("blocked by security policy"));
        assert!(output.contains("forbidden path argument"));
        assert!(output.contains("..\\secret.txt"));
    }

    #[tokio::test]
    async fn run_job_command_blocks_powershell_stop_parsing_native_mutation() {
        // Cron shares the same dialect-aware validator as the shell tool. On a
        // PowerShell runtime, `git --% push` would strip `--%` and hand `push`
        // to native Git while policy only sees `--%`; the bounded grammar must
        // reject it so scheduled jobs cannot launder mutations through it.
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .allowed_commands = vec!["git".into()];
        let job = test_job("git --% push origin main");
        let security = test_security(&config);
        let runtime = crate::platform::NativeRuntime::with_shell("pwsh".into());

        let (success, output) =
            run_job_command_with_runtime(&config, &runtime, &security, &job, false).await;

        assert!(!success);
        assert!(
            output.contains("blocked by security policy"),
            "output: {output}"
        );
    }

    #[tokio::test]
    async fn run_job_command_blocks_powershell_mixed_quoted_provider_path() {
        // A scheduled job must not launder an `Env:` provider read past policy
        // by splitting the provider prefix with a quote: `cat E'nv:'PATH` binds
        // as `Env:PATH` on PowerShell. The bounded grammar rejects the mixed
        // quoted/unquoted token through the same validator cron uses.
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .allowed_commands = vec!["cat".into()];
        let job = test_job("cat E'nv:'PATH");
        let security = test_security(&config);
        let runtime = crate::platform::NativeRuntime::with_shell("pwsh".into());

        let (success, output) =
            run_job_command_with_runtime(&config, &runtime, &security, &job, false).await;

        assert!(!success);
        assert!(
            output.contains("blocked by security policy"),
            "output: {output}"
        );
    }

    #[tokio::test]
    async fn run_job_command_blocks_forbidden_option_assignment_path_argument() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .allowed_commands = vec!["grep".into()];
        let outside_path = absolute_path_outside_workspace();
        let job = test_job(&format!("grep --file={outside_path} root ./src"));
        let security = test_security(&config);

        let (success, output) = run_job_command(&config, &security, &job).await;
        assert!(!success);
        assert!(output.contains("blocked by security policy"));
        assert!(output.contains("forbidden path argument"));
        assert!(output.contains(outside_path));
    }

    #[tokio::test]
    async fn run_job_command_blocks_forbidden_short_option_attached_path_argument() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .allowed_commands = vec!["grep".into()];
        let outside_path = absolute_path_outside_workspace();
        let job = test_job(&format!("grep -f{outside_path} root ./src"));
        let security = test_security(&config);

        let (success, output) = run_job_command(&config, &security, &job).await;
        assert!(!success);
        assert!(output.contains("blocked by security policy"));
        assert!(output.contains("forbidden path argument"));
        assert!(output.contains(outside_path));
    }

    #[tokio::test]
    #[cfg(not(target_os = "windows"))]
    async fn run_job_command_blocks_tilde_user_path_argument() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .allowed_commands = vec!["cat".into()];
        let job = test_job("cat ~root/.ssh/id_rsa");
        let security = test_security(&config);

        let (success, output) = run_job_command(&config, &security, &job).await;
        assert!(!success);
        assert!(output.contains("blocked by security policy"));
        assert!(output.contains("forbidden path argument"));
        assert!(output.contains("~root/.ssh/id_rsa"));
    }

    #[tokio::test]
    #[cfg(not(target_os = "windows"))]
    async fn run_job_command_blocks_input_redirection_path_bypass() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .allowed_commands = vec!["cat".into()];
        let job = test_job("cat </etc/passwd");
        let security = test_security(&config);

        let (success, output) = run_job_command(&config, &security, &job).await;
        assert!(!success);
        assert!(output.contains("blocked by security policy"));
        assert!(output.to_lowercase().contains("not allowed"));
    }

    #[tokio::test]
    async fn run_job_command_blocks_readonly_mode() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .level = crate::security::AutonomyLevel::ReadOnly;
        let job = test_job("echo should-not-run");
        let security = test_security(&config);

        let (success, output) = run_job_command(&config, &security, &job).await;
        assert!(!success);
        assert!(output.contains("blocked by security policy"));
        assert!(output.contains("read-only"));
    }

    #[tokio::test]
    async fn run_job_command_blocks_rate_limited() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config
            .runtime_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .max_actions_per_hour = 0;
        let job = test_job("echo should-not-run");
        let security = test_security(&config);

        let (success, output) = run_job_command(&config, &security, &job).await;
        assert!(!success);
        assert!(output.contains("blocked by security policy"));
        assert!(output.contains("rate limit exceeded"));
    }

    #[cfg(target_os = "windows")]
    fn absolute_path_outside_workspace() -> &'static str {
        r"C:\Windows\win.ini"
    }

    #[cfg(not(target_os = "windows"))]
    fn absolute_path_outside_workspace() -> &'static str {
        "/etc/passwd"
    }

    #[tokio::test]
    #[cfg(not(target_os = "windows"))]
    async fn execute_job_with_retry_recovers_after_first_failure() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config.reliability.scheduler_retries = 1;
        config.reliability.provider_backoff_ms = 1;
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .allowed_commands = vec!["sh".into()];
        let security = test_security(&config);

        tokio::fs::write(
            config.data_dir.join("retry-once.sh"),
            "#!/bin/sh\nif [ -f retry-ok.flag ]; then\n  echo recovered\n  exit 0\nfi\ntouch retry-ok.flag\nexit 1\n",
        )
        .await
        .unwrap();
        let job = test_job("sh ./retry-once.sh");

        let (success, output) = Box::pin(execute_job_with_retry(
            &config,
            &security,
            "test-agent",
            &job,
            None,
            false,
            None,
            None,
        ))
        .await;
        assert!(success);
        assert!(output.contains("recovered"));
    }

    #[tokio::test]
    #[cfg(not(target_os = "windows"))]
    async fn execute_job_with_retry_exhausts_attempts() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config.reliability.scheduler_retries = 1;
        config.reliability.provider_backoff_ms = 1;
        let security = test_security(&config);

        let job = test_job("ls always_missing_for_retry_test");

        let (success, output) = Box::pin(execute_job_with_retry(
            &config,
            &security,
            "test-agent",
            &job,
            None,
            false,
            None,
            None,
        ))
        .await;
        assert!(!success);
        assert!(output.contains("always_missing_for_retry_test"));
    }

    #[test]
    fn agent_job_error_message_preserves_terminal_causes_and_safe_messages() {
        let context = anyhow::Error::new(crate::agent::ContextWindowExceeded {
            estimated_tokens: 65_537,
            model_context_window: 65_536,
            raw_estimated_tokens: 65_537,
            system_tokens: 0,
            tool_schema_tokens: 0,
        })
        .context("maximum context length; https://private.invalid/?key=secret");
        let provider =
            anyhow::Error::new(zeroclaw_providers::ReliableProviderTerminalFailure::new(
                zeroclaw_providers::ReliableProviderTerminalFailureKind::ProviderServer,
                None,
                "private provider response".to_string(),
            ));
        let semantic =
            anyhow::Error::new(zeroclaw_api::model_provider::SemanticEmptyTerminalCompletion);
        let unknown = anyhow::Error::msg("private prompt; https://private.invalid/?key=secret");

        for (error, key) in [
            (&context, "turn-context-window-exceeded-error"),
            (&provider, "cli-agent-error-provider-server"),
            (&semantic, "cli-agent-error-invalid-semantic-completion"),
            (&unknown, "cron-agent-job-failed"),
        ] {
            let output = agent_job_error_message(error);
            assert_eq!(output, crate::i18n::get_required_cli_string(key));
            assert!(!output.contains("private") && !output.contains("secret"));
            assert!(!output.contains("agent job failed:"));
        }
    }

    #[tokio::test]
    async fn run_agent_job_returns_error_without_provider_key() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let mut job = test_job("");
        job.job_type = JobType::Agent;
        job.prompt = Some("Say hello".into());
        let security = test_security(&config);

        let (success, output) =
            Box::pin(run_agent_job(&config, &security, "test-agent", &job, None)).await;
        assert!(!success);
        assert!(!output.trim().is_empty());
        assert!(!output.contains("agent job failed:"));
        assert!(!output.contains("All model providers/models failed"));
    }

    #[tokio::test]
    async fn cron_context_window_failure_delivers_safe_text_without_provider_dispatch() {
        use axum::{Json, Router, routing::post};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use zeroclaw_config::schema::{ModelProviderConfig, OllamaModelProviderConfig};

        // DELIVERY_FN is process-global and other suites install their own
        // handlers; isolate this recorder without changing production state.
        const CHILD_ENV: &str = "ZEROCLAW_CRON_CONTEXT_DELIVERY_TEST_CHILD";
        if std::env::var_os(CHILD_ENV).is_none() {
            let status = tokio::process::Command::new(std::env::current_exe().unwrap())
                .arg("scheduler::tests::cron_context_window_failure_delivers_safe_text_without_provider_dispatch")
                .arg("--exact")
                .arg("--test-threads=1")
                .env(CHILD_ENV, "1")
                .status()
                .await
                .unwrap();
            assert!(
                status.success(),
                "isolated cron delivery test failed: {status}"
            );
            return;
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_route = calls.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move || {
                calls_for_route.fetch_add(1, Ordering::SeqCst);
                async {
                    Json(serde_json::json!({
                        "choices": [{"message": {"role": "assistant", "content": "unexpected dispatch"}, "finish_reason": "stop"}],
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });
        register_recording_delivery_fn();
        let delivered_before = CONTEXT_FAILURES_DELIVERED.load(Ordering::SeqCst);

        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config.memory.backend = "none".to_string();
        config.providers.models.ollama.insert(
            "capacity".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("capacity-model".to_string()),
                    context_window: Some(64),
                    uri: Some(format!("http://{address}")),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config.agents.get_mut(TEST_AGENT).unwrap().model_provider = "ollama.capacity".into();
        config
            .runtime_profiles
            .get_mut(TEST_AGENT)
            .unwrap()
            .max_context_tokens = Some(0);
        let security = test_security(&config);
        let mut job = test_job("");
        job.job_type = JobType::Agent;
        job.prompt = Some("private-context-prompt ".repeat(256));
        job.allowed_tools = Some(vec![]);
        job.uses_memory = false;
        job.delivery = DeliveryConfig {
            mode: "announce".to_string(),
            channel: Some(CONTEXT_FAILURE_CHANNEL.to_string()),
            to: Some("test-target".to_string()),
            ..Default::default()
        };

        let (success, output) =
            Box::pin(run_agent_job(&config, &security, TEST_AGENT, &job, None)).await;
        assert!(!success);
        let expected = crate::i18n::get_required_cli_string("turn-context-window-exceeded-error");
        assert_eq!(output, expected);
        for context in [
            CronDeliveryContext::Scheduled,
            CronDeliveryContext::ToolManual,
            CronDeliveryContext::GatewayManual,
            CronDeliveryContext::RpcManual,
        ] {
            let outcome =
                deliver_and_classify_run_result(&config, &job, success, output.clone(), context)
                    .await;
            assert!(!outcome.success);
            assert_eq!(outcome.status, "error");
            assert_eq!(outcome.output, expected);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            CONTEXT_FAILURES_DELIVERED.load(Ordering::SeqCst) - delivered_before,
            4
        );
        server.abort();
    }

    #[tokio::test]
    async fn agent_cron_run_keeps_workspace_through_shell_on_retry_and_concurrency() {
        use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
        use tokio::net::TcpListener;
        use zeroclaw_config::schema::{ModelProviderConfig, OllamaModelProviderConfig};

        let requests = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let fail_first_request = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let requests_for_handler = Arc::clone(&requests);
        let fail_first_for_handler = Arc::clone(&fail_first_request);
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<serde_json::Value>| {
                requests_for_handler.lock().unwrap().push(body.clone());
                let has_tool_result = body["messages"].as_array().is_some_and(|messages| {
                    messages.iter().any(|message| {
                        message.get("role").and_then(serde_json::Value::as_str) == Some("tool")
                    })
                });
                let fail_this_request =
                    fail_first_for_handler.swap(false, std::sync::atomic::Ordering::SeqCst);
                async move {
                    if fail_this_request {
                        return (StatusCode::OK, "not-json").into_response();
                    }
                    if has_tool_result {
                        return Json(serde_json::json!({
                            "choices": [{"message": {"content": "done"}}]
                        }))
                        .into_response();
                    }
                    let shell_command = if cfg!(windows) {
                        "type .cron-workspace-marker"
                    } else {
                        "cat .cron-workspace-marker"
                    };
                    Json(serde_json::json!({
                        "choices": [{
                            "message": {
                                "content": null,
                                "tool_calls": [{
                                    "id": "call-shell",
                                    "type": "function",
                                    "function": {
                                        "name": "shell",
                                        "arguments": serde_json::json!({
                                            "command": shell_command
                                        })
                                        .to_string()
                                    }
                                }]
                            }
                        }]
                    }))
                    .into_response()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config.memory.backend = "none".to_string();
        config.memory.auto_save = false;
        config.reliability.scheduler_retries = 1;
        config.reliability.provider_backoff_ms = 1;
        config.providers.models.ollama.insert(
            "default".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("cron-workspace-test-model".to_string()),
                    timeout_secs: Some(5),
                    uri: Some(format!("http://{address}")),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config.agents.get_mut(TEST_AGENT).unwrap().model_provider = "ollama.default".into();
        config.risk_profiles.get_mut(TEST_AGENT).unwrap().level =
            crate::security::AutonomyLevel::Full;

        let mut security = test_security(&config);
        let scheduler_workspace = tmp.path().join("scheduler-owned-workspace");
        std::fs::create_dir_all(&scheduler_workspace).unwrap();
        let workspace_marker = "CRON_SCHEDULER_WORKSPACE_MARKER";
        std::fs::write(
            scheduler_workspace.join(".cron-workspace-marker"),
            workspace_marker,
        )
        .unwrap();
        security.workspace_dir = scheduler_workspace.clone();
        assert_ne!(
            security.workspace_dir,
            config.agent_workspace_dir(TEST_AGENT)
        );
        let mut job = test_job("");
        job.job_type = JobType::Agent;
        job.prompt = Some("Read the scheduler workspace marker".into());
        job.allowed_tools = Some(vec!["shell".into()]);
        job.uses_memory = false;

        let authority = zeroclaw_kernel::LiveConfigAuthority::new(config.clone());
        let admission = Some(authority.execution_capability().admit(TEST_AGENT).unwrap());
        let (success, output) = Box::pin(execute_job_with_retry(
            &config,
            &security,
            TEST_AGENT,
            &job,
            None,
            false,
            None,
            admission.clone(),
        ))
        .await;
        assert!(success, "retrying cron agent run failed: {output}");
        assert_eq!(output, "done");

        let sequential = Box::pin(run_agent_job(
            &config,
            &security,
            TEST_AGENT,
            &job,
            admission.clone(),
        ))
        .await;
        assert!(
            sequential.0,
            "repeated cron agent run failed: {:?}",
            sequential.1
        );

        let (concurrent_a, concurrent_b, concurrent_c) = tokio::join!(
            run_agent_job(&config, &security, TEST_AGENT, &job, admission.clone()),
            run_agent_job(&config, &security, TEST_AGENT, &job, admission.clone()),
            run_agent_job(&config, &security, TEST_AGENT, &job, admission.clone()),
        );
        for result in [concurrent_a, concurrent_b, concurrent_c] {
            assert!(result.0, "concurrent cron agent run failed: {:?}", result.1);
        }

        let requests = requests.lock().unwrap();
        let tool_results: Vec<&str> = requests
            .iter()
            .filter_map(|request| {
                request["messages"].as_array()?.iter().find_map(|message| {
                    (message.get("role").and_then(serde_json::Value::as_str) == Some("tool"))
                        .then(|| message.get("content")?.as_str())
                        .flatten()
                })
            })
            .collect();
        assert_eq!(
            tool_results.len(),
            5,
            "each successful run must execute shell once"
        );
        for tool_result in tool_results {
            assert!(
                tool_result.contains(workspace_marker),
                "shell output must contain the scheduler workspace marker, got {tool_result:?}"
            );
        }

        server.abort();
    }

    #[tokio::test]
    async fn run_agent_job_serves_the_job_from_supplied_capabilities() {
        use crate::composition::test_support::{
            NoTools, RecordingMemory, RecordingProviders, STUB_REPLY, recording_capabilities,
        };

        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        if let Some(entry) = config.providers.models.openrouter.get_mut(TEST_AGENT) {
            entry.base.model = Some("test-model".into());
        }
        let mut job = test_job("");
        job.job_type = JobType::Agent;
        job.prompt = Some("Say hello".into());
        let security = test_security(&config);
        let providers = Arc::new(RecordingProviders::default());
        let memory = Arc::new(RecordingMemory::default());
        let capabilities = recording_capabilities(
            Arc::clone(&providers),
            Arc::clone(&memory),
            Arc::new(NoTools),
        );

        let (success, output) = Box::pin(run_agent_job_inner(
            &config,
            Some(&capabilities),
            &security,
            TEST_AGENT,
            &job,
            None,
        ))
        .await;

        assert!(success, "job failed: {output}");
        assert!(output.contains(STUB_REPLY), "unexpected output: {output}");
        let seen = providers.seen.lock();
        assert_eq!(seen.len(), 1, "one provider for the job: {seen:?}");
        assert_eq!(seen[0].agent_alias, TEST_AGENT);
        assert_eq!(seen[0].principal, None);
        drop(seen);
        let agents = memory.agents.lock();
        assert!(
            !agents.is_empty() && agents.iter().all(|alias| alias == TEST_AGENT),
            "the job's memory comes from the memory source: {agents:?}"
        );
    }

    /// Pins current behaviour for the turn-path convergence, which will
    /// change it deliberately: a cron agent job enters the turn
    /// loop stamped `TurnOrigin::Cron` with its job as the internal principal.
    /// The other entry points' stamps are pinned in
    /// `agent::turn_characterization`.
    #[tokio::test]
    async fn characterize_cron_agent_job_turn_origin() {
        use crate::composition::test_support::{
            NoTools, RecordingMemory, RecordingProviders, recording_capabilities,
        };

        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        if let Some(entry) = config.providers.models.openrouter.get_mut(TEST_AGENT) {
            entry.base.model = Some("test-model".into());
        }
        let mut job = test_job("");
        job.job_type = JobType::Agent;
        job.prompt = Some("Say hello".into());
        job.name = Some("char-job".into());
        let security = test_security(&config);
        let capabilities = recording_capabilities(
            Arc::new(RecordingProviders::default()),
            Arc::new(RecordingMemory::default()),
            Arc::new(NoTools),
        );
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));

        let (success, output) = crate::security::ingress::with_test_policy_probe(
            Arc::clone(&seen),
            None,
            Box::pin(run_agent_job_inner(
                &config,
                Some(&capabilities),
                &security,
                TEST_AGENT,
                &job,
                None,
            )),
        )
        .await;

        assert!(success, "job failed: {output}");
        let ingress: Vec<_> = seen
            .lock()
            .iter()
            .map(|observation| observation.ingress.clone())
            .collect();
        assert_eq!(
            ingress,
            [Some(zeroclaw_api::ingress::IngressContext::cron_job(
                "test-job",
                Some("char-job".into()),
            ))],
            "ingress seen by the loop for a cron agent job"
        );
    }

    #[tokio::test]
    async fn run_agent_job_blocks_readonly_mode() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .level = crate::security::AutonomyLevel::ReadOnly;
        let mut job = test_job("");
        job.job_type = JobType::Agent;
        job.prompt = Some("Say hello".into());
        let security = test_security(&config);

        let (success, output) =
            Box::pin(run_agent_job(&config, &security, "test-agent", &job, None)).await;
        assert!(!success);
        assert!(output.contains("blocked by security policy"));
        assert!(output.contains("read-only"));
    }

    #[tokio::test]
    async fn run_agent_job_blocks_rate_limited() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config
            .runtime_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .max_actions_per_hour = 0;
        let mut job = test_job("");
        job.job_type = JobType::Agent;
        job.prompt = Some("Say hello".into());
        let security = test_security(&config);

        let (success, output) =
            Box::pin(run_agent_job(&config, &security, "test-agent", &job, None)).await;
        assert!(!success);
        assert!(output.contains("blocked by security policy"));
        assert!(output.contains("rate limit exceeded"));
    }

    #[tokio::test]
    async fn process_due_jobs_marks_component_ok_even_when_idle() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let component = unique_component("scheduler-idle");

        crate::health::mark_component_error(&component, "pre-existing error");
        process_due_jobs(&config, Vec::new(), &component, &None, None).await;

        let snapshot = crate::health::snapshot_json();
        let entry = &snapshot["components"][component.as_str()];
        assert_eq!(entry["status"], "ok");
        assert!(entry["last_ok"].as_str().is_some());
        assert!(entry["last_error"].is_null());
    }

    #[tokio::test]
    async fn selected_cron_work_cannot_run_as_a_recreated_alias() {
        for manual in [false, true] {
            let tmp = TempDir::new().unwrap();
            let config = test_config(&tmp).await;
            let job = cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo stale").unwrap();
            let authority = zeroclaw_kernel::LiveConfigAuthority::new(config.clone());
            let selection = authority.execution_capability().capture_selection();
            let selected_job = cron::get_job(&config, &job.id).unwrap();
            let (old_alias, mut delete) = {
                let lifecycle = authority.agent_lifecycle();
                let delete = lifecycle.begin_delete(TEST_AGENT).unwrap();
                let commit = authority.begin_config_commit().await.unwrap();
                let mut published = commit.current_config();
                let old_alias = published.agents.remove(TEST_AGENT).unwrap();
                let revision = commit.next_revision().unwrap();
                commit.publish(revision, published).unwrap();
                (old_alias, delete)
            };
            delete.commit_destructive_mutation();
            drop(delete);
            {
                let commit = authority.begin_config_commit().await.unwrap();
                let mut published = commit.current_config();
                published.agents.insert(TEST_AGENT.into(), old_alias);
                let revision = commit.next_revision().unwrap();
                commit.publish(revision, published).unwrap();
            }
            let (tx, mut rx) = tokio::sync::broadcast::channel(4);
            let events = Some(tx);

            if manual {
                let result = run_manual_job_with_selection(
                    &config,
                    &selected_job,
                    CronDeliveryContext::RpcManual,
                    &events,
                    Some(selection),
                )
                .await;
                assert!(!result.success);
                assert!(result.output.contains("changed during admission"));
            } else {
                let claimed = claim_due_jobs(&config, vec![selected_job]);
                assert_eq!(claimed.len(), 1);
                super::process_due_jobs(&config, claimed, "stale-cron", &events, Some(selection))
                    .await;
                assert!(
                    claim_job(&config, &job.id, Utc::now()).unwrap(),
                    "stale rejection releases claim"
                );
                release_job(&config, &job.id).unwrap();
            }
            assert!(cron::list_runs(&config, &job.id, 10).unwrap().is_empty());
            assert_eq!(
                cron::get_job(&config, &job.id).unwrap().last_status,
                job.last_status
            );
            assert!(
                rx.try_recv().is_err(),
                "rejected work must not announce a run"
            );
        }
    }

    #[tokio::test]
    async fn selected_cron_work_rejects_owner_reassignment() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        let job = cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo selected-owner").unwrap();
        config
            .agents
            .get_mut(TEST_AGENT)
            .unwrap()
            .cron_jobs
            .push(job.id.clone());
        config.agents.insert("other".into(), Default::default());
        let authority = zeroclaw_kernel::LiveConfigAuthority::new(config.clone());
        let selection = authority.execution_capability().capture_selection();
        let selected_config = authority.snapshot_config();
        let selected_job = cron::get_job(&selected_config, &job.id).unwrap();
        {
            let mut published = authority.snapshot_config();
            published
                .agents
                .get_mut(TEST_AGENT)
                .unwrap()
                .cron_jobs
                .clear();
            published.agents.get_mut(TEST_AGENT).unwrap().enabled = false;
            published
                .agents
                .get_mut("other")
                .unwrap()
                .cron_jobs
                .push(job.id.clone());
            let commit = authority.begin_config_commit().await.unwrap();
            let revision = commit.next_revision().unwrap();
            commit.publish(revision, published).unwrap();
        }
        let (tx, mut rx) = tokio::sync::broadcast::channel(4);
        let result = run_manual_job_with_selection(
            &selected_config,
            &selected_job,
            CronDeliveryContext::RpcManual,
            &Some(tx),
            Some(selection),
        )
        .await;
        assert!(!result.success);
        assert!(result.output.contains("changed owning agent"));
        assert!(cron::list_runs(&config, &job.id, 10).unwrap().is_empty());
        assert!(
            cron::get_job(&config, &job.id)
                .unwrap()
                .last_status
                .is_none()
        );
        assert!(rx.try_recv().is_err());
        assert_eq!(authority.agent_lifecycle().active_turn_count(TEST_AGENT), 0);
        assert_eq!(authority.agent_lifecycle().active_turn_count("other"), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn precondition_outcomes_reach_scheduled_and_manual_history_without_running_body() {
        use zeroclaw_config::schema::CronPreHookDecl;
        for manual in [false, true] {
            for (hook_command, expected, success, body_runs) in [
                ("true", "ok", true, true),
                ("exit 10", "skipped_precondition", true, false),
                ("exit 7", "precondition_failed", false, false),
            ] {
                let tmp = TempDir::new().unwrap();
                let mut config = test_config(&tmp).await;
                config.risk_profiles.get_mut(TEST_AGENT).unwrap().level =
                    crate::security::AutonomyLevel::Full;
                config
                    .risk_profiles
                    .get_mut(TEST_AGENT)
                    .unwrap()
                    .allowed_commands = vec!["*".into()];
                let id = "hook-case";
                config
                    .agents
                    .get_mut(TEST_AGENT)
                    .unwrap()
                    .cron_jobs
                    .push(id.into());
                config.cron.insert(
                    id.into(),
                    CronJobDecl {
                        command: Some("echo body".into()),
                        schedule: CronScheduleDecl::Every { every_ms: 60_000 },
                        pre_hook: Some(CronPreHookDecl {
                            command: hook_command.into(),
                            timeout_secs: 3,
                        }),
                        ..Default::default()
                    },
                );
                sync_declarative_jobs(&config, &config.cron).unwrap();
                let job = cron::get_job(&config, id).unwrap();
                let (tx, mut events) = tokio::sync::broadcast::channel(4);
                if manual {
                    let result =
                        run_manual_job(&config, &job, CronDeliveryContext::RpcManual, &Some(tx))
                            .await;
                    assert_eq!(result.success, success, "{}", result.output);
                    assert_eq!(result.status, expected);
                } else {
                    let claims = claim_due_jobs(&config, vec![job]);
                    assert_eq!(claims.len(), 1);
                    super::process_due_jobs(&config, claims, "hook-test", &Some(tx), None).await;
                }
                let runs = cron::list_runs(&config, id, 10).unwrap();
                assert_eq!(runs.len(), 1, "{hook_command}, manual={manual}");
                assert_eq!(
                    runs[0].status, expected,
                    "hook={hook_command}, manual={manual}, output={:?}",
                    runs[0].output
                );
                assert_eq!(runs[0].execution.as_deref(), Some(expected));
                if body_runs {
                    assert!(
                        runs[0]
                            .output
                            .as_deref()
                            .unwrap_or_default()
                            .contains("body")
                    );
                } else {
                    assert!(
                        !runs[0]
                            .output
                            .as_deref()
                            .unwrap_or_default()
                            .contains("stdout:\nbody")
                    );
                }
                if hook_command == "exit 10" {
                    assert!(events.try_recv().is_err(), "clean skip must not broadcast");
                } else {
                    assert!(
                        events.try_recv().is_ok(),
                        "a completed or failed run is broadcast"
                    );
                }
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn backup_synthesis_never_applies_a_colliding_declared_hook() {
        use zeroclaw_config::schema::CronPreHookDecl;
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config.risk_profiles.get_mut(TEST_AGENT).unwrap().level =
            crate::security::AutonomyLevel::Full;
        config
            .risk_profiles
            .get_mut(TEST_AGENT)
            .unwrap()
            .allowed_commands = vec!["*".into()];
        config.backup.schedule_cron = Some("0 2 * * *".into());
        let mut job = test_job("echo unused");
        job.id = "__builtin_backup".into();
        job.source = "declarative".into();
        config.cron.insert(
            job.id.clone(),
            CronJobDecl {
                command: Some("echo unrelated".into()),
                pre_hook: Some(CronPreHookDecl {
                    command: "exit 10".into(),
                    timeout_secs: 3,
                }),
                ..Default::default()
            },
        );
        let outcome = execute_with_precondition(
            &config,
            &test_security(&config),
            TEST_AGENT,
            &job,
            None,
            false,
            None,
            None,
        )
        .await;
        assert!(
            matches!(outcome, CronExecutionOutcome::Executed { .. }),
            "the derived backup declaration owns this id"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn precondition_tool_and_generation_receipt_are_enforced() {
        use zeroclaw_api::tool::Tool;
        use zeroclaw_config::schema::CronPreHookDecl;
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config.risk_profiles.get_mut(TEST_AGENT).unwrap().level =
            crate::security::AutonomyLevel::Full;
        config
            .risk_profiles
            .get_mut(TEST_AGENT)
            .unwrap()
            .allowed_commands = vec!["*".into()];
        let id = "tool-hook";
        config
            .agents
            .get_mut(TEST_AGENT)
            .unwrap()
            .cron_jobs
            .push(id.into());
        config.cron.insert(
            id.into(),
            CronJobDecl {
                command: Some("echo body".into()),
                schedule: CronScheduleDecl::Every { every_ms: 60_000 },
                pre_hook: Some(CronPreHookDecl {
                    command: "exit 10".into(),
                    timeout_secs: 3,
                }),
                ..Default::default()
            },
        );
        sync_declarative_jobs(&config, &config.cron).unwrap();
        let security = Arc::new(test_security(&config));
        let runtime = Arc::from(crate::platform::create_runtime(&config.runtime).unwrap());
        let tool = crate::tools::CronRunTool::new_with_runtime(
            Arc::new(config.clone()),
            security,
            TEST_AGENT,
            runtime,
        );
        let result = tool
            .execute(serde_json::json!({"job_id": id}))
            .await
            .unwrap();
        assert!(result.success, "{result:?}");
        assert!(result.output.contains("skipped_precondition"));
        assert_eq!(
            cron::list_runs(&config, id, 10).unwrap()[0].status,
            "skipped_precondition"
        );

        let authority = zeroclaw_kernel::LiveConfigAuthority::new(config.clone());
        let selection = authority.execution_capability().capture_selection();
        let selected = cron::get_job(&config, id).unwrap();
        {
            let commit = authority.begin_config_commit().await.unwrap();
            let mut changed = commit.current_config();
            changed
                .cron
                .get_mut(id)
                .unwrap()
                .pre_hook
                .as_mut()
                .unwrap()
                .command = "true".into();
            let revision = commit.next_revision().unwrap();
            commit.publish(revision, changed).unwrap();
        }
        let result = run_manual_job_with_selection(
            &config,
            &selected,
            CronDeliveryContext::RpcManual,
            &None,
            Some(selection),
        )
        .await;
        assert!(
            !result.success,
            "a changed hook cannot run on an old receipt"
        );
        assert_eq!(cron::list_runs(&config, id, 10).unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn skipped_oneshot_is_retained_but_disabled() {
        use zeroclaw_api::tool::Tool;
        use zeroclaw_config::schema::{CronPreHookDecl, RuntimeKind};
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config.risk_profiles.get_mut(TEST_AGENT).unwrap().level =
            crate::security::AutonomyLevel::Full;
        config
            .risk_profiles
            .get_mut(TEST_AGENT)
            .unwrap()
            .allowed_commands = vec!["*".into()];
        config.scheduler.max_run_history = 1;
        let id = "one-shot-hook";
        config
            .agents
            .get_mut(TEST_AGENT)
            .unwrap()
            .cron_jobs
            .push(id.into());
        config.cron.insert(
            id.into(),
            CronJobDecl {
                command: Some("echo body".into()),
                schedule: CronScheduleDecl::At {
                    at: (Utc::now() + ChronoDuration::minutes(5)).to_rfc3339(),
                },
                pre_hook: Some(CronPreHookDecl {
                    command: "exit 10".into(),
                    timeout_secs: 3,
                }),
                ..Default::default()
            },
        );
        sync_declarative_jobs(&config, &config.cron).unwrap();
        let job = cron::get_job(&config, id).unwrap();
        let claims = claim_due_jobs(&config, vec![job]);
        assert_eq!(claims.len(), 1);
        super::process_due_jobs(&config, claims, "one-shot-hook", &None, None).await;
        assert!(!cron::get_job(&config, id).unwrap().enabled);
        let runs = cron::list_runs(&config, id, 10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(
            runs[0].status, "skipped_precondition",
            "{:?}",
            runs[0].output
        );

        // A later manual run may update the latest summary, but it must not
        // un-consume the scheduled occurrence when reconciliation runs.
        // An unsupported runtime fails the same unchanged hook before it can
        // run; no Docker process or external service is started by this test.
        let mut manual_config = config.clone();
        manual_config.runtime.kind = RuntimeKind::Docker;
        let tool = crate::tools::CronRunTool::new(
            Arc::new(manual_config),
            Arc::new(test_security(&config)),
            TEST_AGENT,
        );
        let manual = tool
            .execute(serde_json::json!({"job_id": id}))
            .await
            .unwrap();
        assert!(!manual.success, "{manual:?}");
        assert_eq!(
            cron::get_job(&config, id).unwrap().last_status.as_deref(),
            Some("precondition_failed")
        );

        // Evaluate catch-up after the designated time, with a fresh database
        // read as on restart. No sleeping or clock change is needed.
        let skipped = cron::get_job(&config, id).unwrap();
        let catch_up_at = skipped.next_run + ChronoDuration::seconds(1);
        sync_declarative_jobs(&config, &config.cron).unwrap();
        let reconciled = cron::get_job(&config, id).unwrap();
        assert!(!reconciled.enabled);
        assert_eq!(reconciled.next_run, skipped.next_run);
        assert_eq!(reconciled.last_status, skipped.last_status);
        assert!(
            crate::store::overdue_jobs_for_execution(&config, catch_up_at)
                .unwrap()
                .is_empty()
        );
        let retained = cron::list_runs(&config, id, 10).unwrap();
        assert_eq!(retained.len(), 1, "the scheduled skip was pruned");
        assert_eq!(retained[0].status, "precondition_failed");

        // Explicit resume may rearm the skipped occurrence. It remains
        // enabled on reconciliation, unlike a skip left untouched at restart.
        cron::resume_job(&config, id).unwrap();
        sync_declarative_jobs(&config, &config.cron).unwrap();
        assert_eq!(
            crate::store::overdue_jobs_for_execution(&config, catch_up_at)
                .unwrap()
                .len(),
            1
        );

        // After a second skip, a deliberately changed timestamp can rearm
        // the job without making the old occurrence due again.
        let claims = claim_due_jobs(
            &config,
            crate::store::overdue_jobs_for_execution(&config, catch_up_at).unwrap(),
        );
        super::process_due_jobs(&config, claims, "one-shot-hook", &None, None).await;
        assert!(!cron::get_job(&config, id).unwrap().enabled);
        let rearmed_at = catch_up_at + ChronoDuration::minutes(5);
        config.cron.get_mut(id).unwrap().schedule = CronScheduleDecl::At {
            at: rearmed_at.to_rfc3339(),
        };
        sync_declarative_jobs(&config, &config.cron).unwrap();
        let rearmed = cron::get_job(&config, id).unwrap();
        assert!(rearmed.enabled);
        assert_eq!(rearmed.next_run, rearmed_at);
        assert!(
            crate::store::overdue_jobs_for_execution(&config, catch_up_at)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            crate::store::overdue_jobs_for_execution(&config, rearmed_at)
                .unwrap()
                .len(),
            1
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn precondition_rechecks_owner_and_denies_unapproved_hook() {
        use zeroclaw_config::schema::CronPreHookDecl;
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config
            .risk_profiles
            .get_mut(TEST_AGENT)
            .unwrap()
            .allowed_commands = vec!["echo".into()];
        let id = "denied-hook";
        config
            .agents
            .get_mut(TEST_AGENT)
            .unwrap()
            .cron_jobs
            .push(id.into());
        config.cron.insert(
            id.into(),
            CronJobDecl {
                command: Some("echo body".into()),
                schedule: CronScheduleDecl::Every { every_ms: 60_000 },
                pre_hook: Some(CronPreHookDecl {
                    command: "true".into(),
                    timeout_secs: 3,
                }),
                ..Default::default()
            },
        );
        sync_declarative_jobs(&config, &config.cron).unwrap();
        let job = cron::get_job(&config, id).unwrap();
        let result = run_manual_job(&config, &job, CronDeliveryContext::RpcManual, &None).await;
        assert!(!result.success);
        assert_eq!(result.status, "precondition_failed");
        let runs = cron::list_runs(&config, id, 10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].execution.as_deref(), Some("precondition_failed"));
        assert!(
            !runs[0]
                .output
                .as_deref()
                .unwrap_or_default()
                .contains("stdout:\nbody")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hook_action_budget_is_shared_with_the_job_body() {
        use zeroclaw_config::schema::CronPreHookDecl;
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config.risk_profiles.get_mut(TEST_AGENT).unwrap().level =
            crate::security::AutonomyLevel::Full;
        config
            .risk_profiles
            .get_mut(TEST_AGENT)
            .unwrap()
            .allowed_commands = vec!["*".into()];
        config
            .runtime_profiles
            .get_mut(TEST_AGENT)
            .unwrap()
            .max_actions_per_hour = 1;
        let id = "budget-hook";
        config
            .agents
            .get_mut(TEST_AGENT)
            .unwrap()
            .cron_jobs
            .push(id.into());
        config.cron.insert(
            id.into(),
            CronJobDecl {
                command: Some("echo body".into()),
                schedule: CronScheduleDecl::Every { every_ms: 60_000 },
                pre_hook: Some(CronPreHookDecl {
                    command: "true".into(),
                    timeout_secs: 3,
                }),
                ..Default::default()
            },
        );
        sync_declarative_jobs(&config, &config.cron).unwrap();
        let job = cron::get_job(&config, id).unwrap();
        let result = run_manual_job(&config, &job, CronDeliveryContext::RpcManual, &None).await;
        assert!(!result.success);
        assert!(
            result.output.contains("rate limit") || result.output.contains("budget"),
            "{}",
            result.output
        );
        assert!(!result.output.contains("stdout:\nbody"));
    }

    #[tokio::test]
    async fn declarative_reassignment_during_selection_refuses_old_enabled_owner() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        let id = "daily-owner-change";
        config
            .agents
            .get_mut(TEST_AGENT)
            .unwrap()
            .cron_jobs
            .push(id.into());
        config.agents.insert("other".into(), Default::default());
        config.cron.insert(
            id.into(),
            CronJobDecl {
                command: Some("echo old-owner-must-not-run".into()),
                schedule: CronScheduleDecl::Every { every_ms: 60_000 },
                ..Default::default()
            },
        );
        sync_declarative_jobs(&config, &config.cron).unwrap();
        let authority = zeroclaw_kernel::LiveConfigAuthority::new(config.clone());
        let selection = authority.execution_capability().capture_selection();
        let job = cron::get_job(&config, id).unwrap();
        assert_eq!(job.agent_alias, TEST_AGENT);
        {
            let commit = authority.begin_config_commit().await.unwrap();
            let mut next = commit.current_config();
            next.agents.get_mut(TEST_AGENT).unwrap().cron_jobs.clear();
            next.agents
                .get_mut("other")
                .unwrap()
                .cron_jobs
                .push(id.into());
            assert!(next.agents[TEST_AGENT].enabled);
            let revision = commit.next_revision().unwrap();
            commit.publish(revision, next).unwrap();
        }
        let claimed = claim_due_jobs(&config, vec![job]);
        assert_eq!(claimed.len(), 1);
        let (tx, mut events) = tokio::sync::broadcast::channel(4);
        super::process_due_jobs(
            &config,
            claimed,
            "declarative-reassign",
            &Some(tx),
            Some(selection),
        )
        .await;
        assert!(cron::list_runs(&config, id, 10).unwrap().is_empty());
        assert!(events.try_recv().is_err());
        assert!(
            claim_job(&config, id, Utc::now()).unwrap(),
            "rejected work must release its claim"
        );
        release_job(&config, id).unwrap();
    }

    #[tokio::test]
    async fn declarative_payload_change_after_selection_refuses_manual_and_scheduled() {
        for manual in [false, true] {
            let tmp = TempDir::new().unwrap();
            let mut config = test_config(&tmp).await;
            let id = "changing-declaration";
            config
                .agents
                .get_mut(TEST_AGENT)
                .unwrap()
                .cron_jobs
                .push(id.into());
            config.cron.insert(
                id.into(),
                CronJobDecl {
                    name: Some("old-name".into()),
                    command: Some("echo old".into()),
                    schedule: CronScheduleDecl::Every { every_ms: 60_000 },
                    ..Default::default()
                },
            );
            sync_declarative_jobs(&config, &config.cron).unwrap();
            let job = cron::get_job(&config, id).unwrap();
            let authority = zeroclaw_kernel::LiveConfigAuthority::new(config.clone());
            let selection = authority.execution_capability().capture_selection();
            {
                let commit = authority.begin_config_commit().await.unwrap();
                let mut next = commit.current_config();
                next.cron.get_mut(id).unwrap().command = Some("echo new".into());
                let revision = commit.next_revision().unwrap();
                commit.publish(revision, next).unwrap();
            }
            let (tx, mut events) = tokio::sync::broadcast::channel(4);
            if manual {
                let result = run_manual_job_with_selection(
                    &config,
                    &job,
                    CronDeliveryContext::RpcManual,
                    &Some(tx),
                    Some(selection),
                )
                .await;
                assert!(!result.success, "stale manual body must not execute");
            } else {
                let claimed = claim_due_jobs(&config, vec![job]);
                assert_eq!(claimed.len(), 1);
                super::process_due_jobs(
                    &config,
                    claimed,
                    "declarative-changed",
                    &Some(tx),
                    Some(selection),
                )
                .await;
            }
            assert!(events.try_recv().is_err());
            assert!(cron::list_runs(&config, id, 10).unwrap().is_empty());
            assert!(claim_job(&config, id, Utc::now()).unwrap());
            release_job(&config, id).unwrap();
        }
    }

    #[tokio::test]
    async fn matched_declarative_row_executes_and_reconciled_changes_resume() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        let id = "matching-declaration";
        config
            .agents
            .get_mut(TEST_AGENT)
            .unwrap()
            .cron_jobs
            .push(id.into());
        config.cron.insert(
            id.into(),
            CronJobDecl {
                command: Some("echo first".into()),
                schedule: CronScheduleDecl::Every { every_ms: 60_000 },
                ..Default::default()
            },
        );
        sync_declarative_jobs(&config, &config.cron).unwrap();
        let initial = cron::get_job(&config, id).unwrap();
        let result = run_manual_job(&config, &initial, CronDeliveryContext::RpcManual, &None).await;
        assert!(result.success, "{}", result.output);
        assert!(result.output.contains("first"));
        config.cron.get_mut(id).unwrap().command = Some("echo second".into());
        let stale = run_manual_job(&config, &initial, CronDeliveryContext::RpcManual, &None).await;
        assert!(!stale.success);
        sync_declarative_jobs(&config, &config.cron).unwrap();
        let current = cron::get_job(&config, id).unwrap();
        let result = run_manual_job(&config, &current, CronDeliveryContext::RpcManual, &None).await;
        assert!(result.success, "{}", result.output);
        assert!(result.output.contains("second"));
        assert_eq!(cron::list_runs(&config, id, 10).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn edited_row_after_selection_refuses_manual_and_scheduled() {
        for manual in [false, true] {
            let tmp = TempDir::new().unwrap();
            let config = test_config(&tmp).await;
            let job =
                cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo before-edit").unwrap();
            let (tx, mut events) = tokio::sync::broadcast::channel(4);
            if manual {
                cron::update_job(
                    &config,
                    &job.id,
                    cron::CronJobPatch {
                        command: Some("echo after-edit".into()),
                        ..Default::default()
                    },
                )
                .unwrap();
                let result =
                    run_manual_job(&config, &job, CronDeliveryContext::RpcManual, &Some(tx)).await;
                assert!(!result.success);
            } else {
                let claimed = claim_due_jobs(&config, vec![job.clone()]);
                assert_eq!(claimed.len(), 1);
                cron::update_job(
                    &config,
                    &job.id,
                    cron::CronJobPatch {
                        command: Some("echo after-edit".into()),
                        ..Default::default()
                    },
                )
                .unwrap();
                super::process_due_jobs(&config, claimed, "edited-row", &Some(tx), None).await;
            }
            assert!(events.try_recv().is_err());
            assert!(cron::list_runs(&config, &job.id, 10).unwrap().is_empty());
            assert!(claim_job(&config, &job.id, Utc::now()).unwrap());
            release_job(&config, &job.id).unwrap();
        }
    }

    #[tokio::test]
    async fn stale_claim_at_execution_returns_a_fluent_refusal() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let job = cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo before-edit").unwrap();
        let claims = claim_due_jobs(&config, vec![job.clone()]);
        assert_eq!(claims.len(), 1);
        cron::update_job(
            &config,
            &job.id,
            cron::CronJobPatch {
                command: Some("echo after-edit".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let (_, success, output) = execute_and_persist_job(
            &config,
            &test_security(&config),
            TEST_AGENT,
            &job,
            "stale-claim-test",
            None,
            claims[0].token.as_deref(),
        )
        .await;
        assert!(!success);
        let localized =
            crate::i18n::get_cli_string_with_args("cron-stale-selection", &[("id", &job.id)])
                .expect("stale-selection message must exist in Fluent");
        assert_eq!(output, localized);
        assert!(output.contains(&job.id));
        assert!(cron::list_runs(&config, &job.id, 10).unwrap().is_empty());
    }

    #[tokio::test]
    async fn closed_queued_cron_admission_does_not_execute_or_persist() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let job = cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo stale").unwrap();
        let authority = zeroclaw_kernel::LiveConfigAuthority::new(config.clone());
        let admission = authority.execution_capability().admit(TEST_AGENT).unwrap();
        let claimed = claim_due_jobs(&config, vec![job.clone()]);
        assert_eq!(claimed.len(), 1);
        authority.close_agent_lifecycle();
        let (_, success, output) = execute_and_persist_job(
            &config,
            &test_security(&config),
            TEST_AGENT,
            &job,
            "closed-cron",
            Some(admission),
            claimed[0].token.as_deref(),
        )
        .await;
        assert!(!success);
        assert!(output.contains("lifecycle generation is closing"));
        assert!(cron::list_runs(&config, &job.id, 10).unwrap().is_empty());
        drop(claimed);
        assert!(claim_job(&config, &job.id, Utc::now()).unwrap());
        release_job(&config, &job.id).unwrap();
    }

    #[tokio::test]
    async fn process_due_jobs_failure_does_not_mark_component_unhealthy() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let job = test_job("ls definitely_missing_file_for_scheduler_component_health_test");
        let component = unique_component("scheduler-fail");

        crate::health::mark_component_ok(&component);
        process_due_jobs(&config, vec![job], &component, &None, None).await;

        let snapshot = crate::health::snapshot_json();
        let entry = &snapshot["components"][component.as_str()];
        assert_eq!(entry["status"], "ok");
    }

    /// The poll loop, driven with shell jobs that `sleep`, which the Windows
    /// shells do not have.
    #[cfg(not(target_os = "windows"))]
    mod poll_loop {
        use super::*;

        /// A config whose test agent may run `sleep` and `echo` as often as the
        /// poll-loop tests need, with `max_concurrent` scheduler slots.
        async fn poll_test_config(tmp: &TempDir, max_concurrent: usize) -> Config {
            let mut config = test_config(tmp).await;
            config.scheduler.max_concurrent = max_concurrent;
            config.scheduler.max_run_history = 1_000;
            config
                .risk_profiles
                .entry(TEST_AGENT.into())
                .or_default()
                .allowed_commands = vec!["sleep".into(), "echo".into()];
            config
                .runtime_profiles
                .entry(TEST_AGENT.into())
                .or_default()
                .max_actions_per_hour = u32::MAX;
            config
        }

        /// A recurring shell job first due `every_ms` from now, and again
        /// `every_ms` after each run.
        fn add_every_job(config: &Config, every_ms: u64, command: &str) -> CronJob {
            cron::add_shell_job(
                config,
                TEST_AGENT,
                None,
                Schedule::Every { every_ms },
                command,
            )
            .unwrap()
        }

        /// The job's finished runs, oldest first.
        fn runs_oldest_first(config: &Config, job: &CronJob) -> Vec<cron::CronRun> {
            let mut runs = cron::list_runs(config, &job.id, 1_000).unwrap();
            runs.reverse();
            runs
        }

        const TEST_POLL_EVERY: Duration = Duration::from_millis(50);

        /// Whether the job holds its in-flight claim: it is due within a second,
        /// yet `due_jobs` does not offer it.
        fn is_claimed(config: &Config, job: &CronJob) -> bool {
            !due_jobs(config, Utc::now() + ChronoDuration::seconds(1))
                .unwrap()
                .iter()
                .any(|due| due.id == job.id)
        }

        /// Drive `poll` until `done` holds or `within` passes, and return whether
        /// `done` held. The poll loop must not return meanwhile.
        async fn drive_until<F: std::future::Future<Output = Result<()>>>(
            mut poll: std::pin::Pin<&mut F>,
            within: Duration,
            mut done: impl FnMut() -> bool,
        ) -> bool {
            let deadline = tokio::time::Instant::now() + within;
            loop {
                tokio::select! {
                    result = poll.as_mut() => panic!("the poll loop returned early: {result:?}"),
                    () = tokio::time::sleep(Duration::from_millis(25)) => {
                        if done() {
                            return true;
                        }
                        if tokio::time::Instant::now() >= deadline {
                            return false;
                        }
                    }
                }
            }
        }

        /// Run the poll loop until `done` holds or `within` passes, then drop it,
        /// which drops any job still running. Returns whether `done` held.
        async fn poll_until(
            config: &Config,
            poll_every: Duration,
            within: Duration,
            done: impl FnMut() -> bool,
        ) -> bool {
            let events = None;
            let cancel = CancellationToken::new();
            let component = unique_component("scheduler-poll");
            let poll = poll_due_jobs(config, &events, &cancel, None, &component, poll_every);
            tokio::pin!(poll);
            drive_until(poll.as_mut(), within, done).await
        }

        #[tokio::test]
        async fn a_long_job_does_not_hold_back_other_due_jobs() {
            let tmp = TempDir::new().unwrap();
            let config = poll_test_config(&tmp, 4).await;
            let long = add_every_job(&config, 50, "sleep 30");
            let short = add_every_job(&config, 50, "echo short");

            let short_ran_three_times =
                poll_until(&config, TEST_POLL_EVERY, Duration::from_secs(20), || {
                    runs_oldest_first(&config, &short).len() >= 3
                })
                .await;

            assert!(
                short_ran_three_times,
                "a due job must start while a long job from an earlier poll still runs"
            );
            assert!(
                runs_oldest_first(&config, &long).is_empty(),
                "the long job is still on its first run"
            );
        }

        #[tokio::test]
        async fn max_concurrent_caps_running_jobs_across_polls() {
            let tmp = TempDir::new().unwrap();
            let config = poll_test_config(&tmp, 2).await;
            // `first` takes a slot; `second` falls due in a later poll and takes
            // the other; `third` falls due while both run and has to wait.
            let first = add_every_job(&config, 50, "sleep 3");
            let second = add_every_job(&config, 400, "sleep 3");
            let third = add_every_job(&config, 800, "echo third");

            let all_ran = poll_until(&config, TEST_POLL_EVERY, Duration::from_secs(40), || {
                [&first, &second, &third]
                    .iter()
                    .all(|job| !runs_oldest_first(&config, job).is_empty())
            })
            .await;
            assert!(all_ran, "every job runs once");

            let first = &runs_oldest_first(&config, &first)[0];
            let second = &runs_oldest_first(&config, &second)[0];
            let third = &runs_oldest_first(&config, &third)[0];
            assert!(
                second.started_at < first.finished_at,
                "the second job starts in a later poll while the first one runs"
            );
            assert!(
                third.started_at >= first.finished_at.min(second.finished_at),
                "with both slots busy the third job waits for one to free up, \
                 although it fell due in a poll of its own"
            );
        }

        #[tokio::test]
        async fn a_freed_slot_goes_at_once_to_a_job_due_at_the_last_poll() {
            let tmp = TempDir::new().unwrap();
            let config = poll_test_config(&tmp, 1).await;
            let first = add_every_job(&config, 100, "sleep 1");
            tokio::time::sleep(Duration::from_millis(10)).await;
            let waiting = add_every_job(&config, 100, "echo waiting");
            // Both are due at the first poll; the second poll is a minute away.
            tokio::time::sleep(Duration::from_millis(200)).await;

            let waiting_ran = poll_until(
                &config,
                Duration::from_secs(60),
                Duration::from_secs(20),
                || !runs_oldest_first(&config, &waiting).is_empty(),
            )
            .await;
            assert!(
                waiting_ran,
                "the waiting job takes the slot when the first job ends, not at the next poll"
            );
            let first = &runs_oldest_first(&config, &first)[0];
            let waiting = &runs_oldest_first(&config, &waiting)[0];
            assert!(
                waiting.started_at >= first.finished_at,
                "with one slot the waiting job starts after the first one ends"
            );
        }

        #[tokio::test]
        async fn a_finished_job_does_not_start_again_before_the_next_poll() {
            let tmp = TempDir::new().unwrap();
            let config = poll_test_config(&tmp, 4).await;
            // Due again 1 ms after each run ends, so only the next poll may
            // start it again; that poll is a minute away.
            let job = add_every_job(&config, 1, "echo again");
            tokio::time::sleep(Duration::from_millis(20)).await;

            let _ = poll_until(
                &config,
                Duration::from_secs(60),
                Duration::from_secs(2),
                || false,
            )
            .await;
            assert_eq!(
                runs_oldest_first(&config, &job).len(),
                1,
                "a freed slot goes only to jobs that were due at the last poll"
            );
        }

        #[tokio::test]
        async fn a_running_job_is_not_started_again_by_later_polls() {
            let tmp = TempDir::new().unwrap();
            let config = poll_test_config(&tmp, 4).await;
            // `long` is due again 50 ms after it starts, so every poll during its
            // run would start it again if its claim did not hold.
            let long = add_every_job(&config, 50, "sleep 2");
            let short = add_every_job(&config, 200, "echo short");

            let long_ran_twice =
                poll_until(&config, TEST_POLL_EVERY, Duration::from_secs(40), || {
                    runs_oldest_first(&config, &long).len() >= 2
                })
                .await;
            assert!(long_ran_twice, "the long job runs twice in a row");

            let long_runs = runs_oldest_first(&config, &long);
            for pair in long_runs.windows(2) {
                assert!(
                    pair[1].started_at >= pair[0].finished_at,
                    "a run of the long job started before its previous run ended: {long_runs:?}"
                );
            }
            let short_runs_during_first_long_run = runs_oldest_first(&config, &short)
                .iter()
                .filter(|run| run.started_at < long_runs[0].finished_at)
                .count();
            assert!(
                short_runs_during_first_long_run >= 3,
                "polls kept starting the short job during the long run, \
                 got {short_runs_during_first_long_run} runs"
            );
        }

        #[tokio::test]
        async fn cancellation_starts_nothing_new_and_lets_running_jobs_finish() {
            let tmp = TempDir::new().unwrap();
            let config = poll_test_config(&tmp, 4).await;
            let running = add_every_job(&config, 50, "sleep 1");
            let events = None;
            let cancel = CancellationToken::new();
            let component = unique_component("scheduler-cancel");
            let poll = poll_due_jobs(&config, &events, &cancel, None, &component, TEST_POLL_EVERY);
            tokio::pin!(poll);

            let claimed = drive_until(poll.as_mut(), Duration::from_secs(20), || {
                is_claimed(&config, &running)
            })
            .await;
            assert!(claimed, "the first job is claimed and running");
            // Due within two polls, while the first job still has most of its
            // second to go.
            let late = add_every_job(&config, 100, "echo late");
            cancel.cancel();

            tokio::time::timeout(Duration::from_secs(20), poll)
                .await
                .expect("the loop returns once the running job ends")
                .unwrap();
            assert_eq!(
                runs_oldest_first(&config, &running).len(),
                1,
                "the running job finishes and is recorded"
            );
            assert!(
                runs_oldest_first(&config, &late).is_empty(),
                "no job starts after cancellation"
            );
        }

        #[tokio::test]
        async fn dropping_the_scheduler_keeps_an_active_claim_until_process_restart() {
            let tmp = TempDir::new().unwrap();
            let config = poll_test_config(&tmp, 4).await;
            let job = add_every_job(&config, 50, "sleep 30");

            let claimed = poll_until(&config, TEST_POLL_EVERY, Duration::from_secs(20), || {
                is_claimed(&config, &job)
            })
            .await;
            assert!(
                claimed,
                "the job is claimed and running when the loop drops"
            );

            assert!(runs_oldest_first(&config, &job).is_empty());
            assert_eq!(clear_stale_locks(&config).unwrap(), 0);
            assert!(
                !due_jobs(&config, Utc::now())
                    .unwrap()
                    .iter()
                    .any(|due| due.id == job.id),
                "an interrupted active run remains claimed in this process"
            );
        }

        #[tokio::test]
        async fn a_job_that_cannot_start_leaves_its_slot_to_the_next_due_job() {
            const BLOCKED_AGENT: &str = "blocked-agent";
            let tmp = TempDir::new().unwrap();
            let mut config = poll_test_config(&tmp, 1).await;
            config.scheduler.max_tasks = 1;
            let blocked = config.agents[TEST_AGENT].clone();
            config.agents.insert(BLOCKED_AGENT.into(), blocked);
            // Due first: every poll picks it before the healthy job.
            let refused = cron::add_shell_job(
                &config,
                BLOCKED_AGENT,
                None,
                Schedule::Every { every_ms: 50 },
                "echo refused",
            )
            .unwrap();
            let healthy = add_every_job(&config, 200, "echo healthy");
            // A regular file where the blocked agent's workspace directory
            // goes, so `SecurityPolicy::for_agent` cannot create it.
            let workspace = config.agent_workspace_dir(BLOCKED_AGENT);
            if workspace.is_dir() {
                std::fs::remove_dir_all(&workspace).unwrap();
            }
            std::fs::create_dir_all(workspace.parent().unwrap()).unwrap();
            std::fs::write(&workspace, "not a directory").unwrap();
            assert!(
                SecurityPolicy::for_agent(&config, BLOCKED_AGENT).is_err(),
                "the blocked agent has no security policy, so its job is refused"
            );

            let healthy_ran = poll_until(&config, TEST_POLL_EVERY, Duration::from_secs(10), || {
                !runs_oldest_first(&config, &healthy).is_empty()
            })
            .await;
            assert!(
                healthy_ran,
                "with one slot, a job that cannot start must not keep the job due after it from running"
            );
            assert!(runs_oldest_first(&config, &refused).is_empty());
            assert!(
                !is_claimed(&config, &refused),
                "the refused job is released, not left claimed"
            );
        }

        #[tokio::test]
        async fn max_tasks_limits_the_jobs_started_per_poll_refills_included() {
            let tmp = TempDir::new().unwrap();
            let mut config = poll_test_config(&tmp, 4).await;
            config.scheduler.max_tasks = 1;
            let first = add_every_job(&config, 50, "echo first");
            let second = add_every_job(&config, 50, "echo second");
            // Both are due at the first poll; the second poll is a minute away.
            tokio::time::sleep(Duration::from_millis(100)).await;

            let _ = poll_until(
                &config,
                Duration::from_secs(60),
                Duration::from_secs(2),
                || false,
            )
            .await;
            let runs = runs_oldest_first(&config, &first).len()
                + runs_oldest_first(&config, &second).len();
            assert_eq!(
                runs, 1,
                "with max_tasks = 1 one job starts per poll; a finished run does not start \
                 the other due job before the next poll"
            );
        }
    }

    #[tokio::test]
    async fn persist_job_result_records_run_and_reschedules_shell_job() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let job = cron::add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();
        let started = Utc::now();
        let finished = started + ChronoDuration::milliseconds(10);

        let success = persist_job_result(
            &config,
            &job,
            &job.agent_alias,
            true,
            "ok",
            started,
            finished,
        )
        .await;
        assert!(success);

        let runs = cron::list_runs(&config, &job.id, 10).unwrap();
        assert_eq!(runs.len(), 1);
        let updated = cron::get_job(&config, &job.id).unwrap();
        assert_eq!(updated.last_status.as_deref(), Some("ok"));
    }

    #[tokio::test]
    async fn persist_job_result_uses_one_write_connection_for_recurring_job() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let job = cron::add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();
        let started = Utc::now();
        let finished = started + ChronoDuration::milliseconds(10);

        crate::store::reset_write_connection_count_for_tests(&config);
        let success = persist_job_result(
            &config,
            &job,
            &job.agent_alias,
            true,
            "ok",
            started,
            finished,
        )
        .await;

        assert!(success);
        assert_eq!(crate::store::write_connection_count_for_tests(&config), 1);
    }

    #[tokio::test]
    async fn persist_job_result_prunes_run_history_and_updates_last_fields() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config.scheduler.max_run_history = 2;
        let job = cron::add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();
        let base = Utc::now();

        for idx in 0..3 {
            let started = base + ChronoDuration::seconds(idx);
            let finished = started + ChronoDuration::milliseconds(10);
            let output = format!("run-{idx}");

            let success = persist_job_result(
                &config,
                &job,
                &job.agent_alias,
                true,
                &output,
                started,
                finished,
            )
            .await;
            assert!(success);
        }

        let runs = cron::list_runs(&config, &job.id, 10).unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].output.as_deref(), Some("run-2"));
        assert_eq!(runs[1].output.as_deref(), Some("run-1"));

        let updated = cron::get_job(&config, &job.id).unwrap();
        assert_eq!(updated.last_status.as_deref(), Some("ok"));
        assert_eq!(updated.last_output.as_deref(), Some("run-2"));
        assert!(updated.last_run.is_some());
    }

    #[tokio::test]
    async fn persist_job_result_rolls_back_run_history_when_job_state_update_fails() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let job = cron::add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();
        let original_next_run = job.next_run;
        let started = Utc::now();
        let finished = started + ChronoDuration::milliseconds(10);

        let conn =
            rusqlite::Connection::open(config.data_dir.join("cron").join("jobs.db")).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_cron_job_update
             BEFORE UPDATE ON cron_jobs
             BEGIN
                 SELECT RAISE(ABORT, 'blocked update');
             END;",
        )
        .unwrap();
        drop(conn);

        let success = persist_job_result(
            &config,
            &job,
            &job.agent_alias,
            true,
            "ok",
            started,
            finished,
        )
        .await;

        assert!(success);
        assert!(cron::list_runs(&config, &job.id, 10).unwrap().is_empty());

        let stored = cron::get_job(&config, &job.id).unwrap();
        assert_eq!(stored.next_run, original_next_run);
        assert!(stored.last_run.is_none());
        assert!(stored.last_status.is_none());
        assert!(stored.last_output.is_none());
    }

    #[tokio::test]
    async fn persist_job_result_success_deletes_one_shot() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let at = Utc::now() + ChronoDuration::minutes(10);
        let job = cron::add_agent_job(
            &config,
            TEST_AGENT,
            Some("one-shot".into()),
            crate::cron::Schedule::At { at },
            "Hello",
            SessionTarget::Isolated,
            None,
            None,
            true,
            None,
            true,
        )
        .unwrap();
        let started = Utc::now();
        let finished = started + ChronoDuration::milliseconds(10);

        let success = persist_job_result(
            &config,
            &job,
            &job.agent_alias,
            true,
            "ok",
            started,
            finished,
        )
        .await;
        assert!(success);
        let lookup = cron::get_job(&config, &job.id);
        assert!(lookup.is_err());

        // The one-shot's durable record survives the job deletion: status,
        // outcome triple, and provenance stay queryable after the job row
        // is gone.
        let runs = cron::list_runs(&config, &job.id, 10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "ok");
        assert_eq!(runs[0].execution.as_deref(), Some("ok"));
        assert_eq!(runs[0].delivery.as_deref(), Some("not_required"));
        assert_eq!(runs[0].persistence.as_deref(), Some("not_bound"));
        assert_eq!(
            runs[0].principal,
            Some(zeroclaw_api::ingress::InternalPrincipal::Cron {
                job_id: job.id.clone(),
                job_name: Some("one-shot".to_string()),
            })
        );
        assert_eq!(
            runs[0].executing_agent.as_deref(),
            Some(job.agent_alias.as_str())
        );
    }

    #[tokio::test]
    async fn persist_job_result_stamps_resolved_executor_for_migrated_alias() {
        // A migrated row carries an empty `agent_alias`; execution resolves
        // the owner through config membership, and the run record must
        // report that resolved identity, never the empty column value.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let mut job = cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo ok").unwrap();
        job.agent_alias = String::new();
        let started = Utc::now();
        let finished = started + ChronoDuration::milliseconds(10);

        let success = persist_job_result(
            &config,
            &job,
            "resolved-owner",
            true,
            "ok",
            started,
            finished,
        )
        .await;
        assert!(success);

        let runs = cron::list_runs(&config, &job.id, 10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].executing_agent.as_deref(), Some("resolved-owner"));
    }

    #[tokio::test]
    async fn persist_job_result_failure_disables_one_shot() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let at = Utc::now() + ChronoDuration::minutes(10);
        let job = cron::add_agent_job(
            &config,
            TEST_AGENT,
            Some("one-shot".into()),
            crate::cron::Schedule::At { at },
            "Hello",
            SessionTarget::Isolated,
            None,
            None,
            true,
            None,
            true,
        )
        .unwrap();
        let started = Utc::now();
        let finished = started + ChronoDuration::milliseconds(10);

        let success = persist_job_result(
            &config,
            &job,
            &job.agent_alias,
            false,
            "boom",
            started,
            finished,
        )
        .await;
        assert!(!success);
        let updated = cron::get_job(&config, &job.id).unwrap();
        assert!(!updated.enabled);
        assert_eq!(updated.last_status.as_deref(), Some("error"));
    }

    #[tokio::test]
    async fn persist_job_result_uses_one_write_connection_for_failed_one_shot_disable() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let at = Utc::now() + ChronoDuration::minutes(10);
        let job = cron::add_agent_job(
            &config,
            "test-agent",
            Some("one-shot".into()),
            crate::cron::Schedule::At { at },
            "Hello",
            SessionTarget::Isolated,
            None,
            None,
            true,
            None,
            true,
        )
        .unwrap();
        let started = Utc::now();
        let finished = started + ChronoDuration::milliseconds(10);

        crate::store::reset_write_connection_count_for_tests(&config);
        let success = persist_job_result(
            &config,
            &job,
            &job.agent_alias,
            false,
            "boom",
            started,
            finished,
        )
        .await;

        assert!(!success);
        assert_eq!(crate::store::write_connection_count_for_tests(&config), 1);
    }

    #[tokio::test]
    async fn persist_job_result_falls_back_to_state_update_when_history_prune_fails() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config.scheduler.max_run_history = 1;
        let job = cron::add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();
        let original_next_run = job.next_run;
        let seed_started = Utc::now() - ChronoDuration::minutes(20);
        let seed_finished = seed_started + ChronoDuration::milliseconds(10);
        let started = Utc::now();
        let finished = started + ChronoDuration::milliseconds(10);

        let conn =
            rusqlite::Connection::open(config.data_dir.join("cron").join("jobs.db")).unwrap();
        conn.execute(
            "INSERT INTO cron_runs (job_id, started_at, finished_at, status, output, duration_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                job.id,
                seed_started.to_rfc3339(),
                seed_finished.to_rfc3339(),
                "seed",
                "seed",
                10,
            ],
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_cron_run_prune
             BEFORE DELETE ON cron_runs
             BEGIN
                 SELECT RAISE(ABORT, 'blocked prune');
             END;",
        )
        .unwrap();
        drop(conn);

        let success = persist_job_result(
            &config,
            &job,
            &job.agent_alias,
            true,
            "ok",
            started,
            finished,
        )
        .await;
        assert!(success);

        let runs = cron::list_runs(&config, &job.id, 10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "seed");

        let updated = cron::get_job(&config, &job.id).unwrap();
        assert_eq!(updated.last_status.as_deref(), Some("ok"));
        assert_eq!(updated.last_output.as_deref(), Some("ok"));
        assert!(updated.last_run.is_some());
        assert!(updated.next_run >= original_next_run);
    }

    #[tokio::test]
    async fn persist_job_result_falls_back_to_disable_when_auto_delete_history_insert_fails() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let at = Utc::now() + ChronoDuration::minutes(10);
        let job =
            cron::add_once_at(&config, "test-agent", at, "echo one-shot-shell", None).unwrap();
        assert!(job.delete_after_run);
        let started = Utc::now();
        let finished = started + ChronoDuration::milliseconds(10);

        let conn =
            rusqlite::Connection::open(config.data_dir.join("cron").join("jobs.db")).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_cron_run_insert
             BEFORE INSERT ON cron_runs
             BEGIN
                 SELECT RAISE(ABORT, 'blocked insert');
             END;",
        )
        .unwrap();
        drop(conn);

        let success = persist_job_result(
            &config,
            &job,
            &job.agent_alias,
            true,
            "ok",
            started,
            finished,
        )
        .await;
        assert!(success);

        let updated = cron::get_job(&config, &job.id).unwrap();
        assert!(!updated.enabled);
        assert_eq!(updated.last_status.as_deref(), Some("ok"));
        assert_eq!(updated.last_output.as_deref(), Some("ok"));
        assert!(cron::list_runs(&config, &job.id, 10).unwrap().is_empty());
    }

    #[tokio::test]
    async fn persist_job_result_success_deletes_one_shot_shell_job() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let at = Utc::now() + ChronoDuration::minutes(10);
        let job =
            cron::add_once_at(&config, "test-agent", at, "echo one-shot-shell", None).unwrap();
        assert!(job.delete_after_run);
        let started = Utc::now();
        let finished = started + ChronoDuration::milliseconds(10);

        let success = persist_job_result(
            &config,
            &job,
            &job.agent_alias,
            true,
            "ok",
            started,
            finished,
        )
        .await;
        assert!(success);
        let lookup = cron::get_job(&config, &job.id);
        assert!(lookup.is_err());
    }

    #[tokio::test]
    async fn persist_job_result_failure_disables_one_shot_shell_job() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let at = Utc::now() + ChronoDuration::minutes(10);
        let job =
            cron::add_once_at(&config, "test-agent", at, "echo one-shot-shell", None).unwrap();
        assert!(job.delete_after_run);
        let started = Utc::now();
        let finished = started + ChronoDuration::milliseconds(10);

        let success = persist_job_result(
            &config,
            &job,
            &job.agent_alias,
            false,
            "boom",
            started,
            finished,
        )
        .await;
        assert!(!success);
        let updated = cron::get_job(&config, &job.id).unwrap();
        assert!(!updated.enabled);
        assert_eq!(updated.last_status.as_deref(), Some("error"));
    }

    #[tokio::test]
    async fn persist_job_result_delivery_stubbed_succeeds() {
        // Delivery is stubbed (moved to zeroclaw-channels orchestrator).
        // This test verifies the stub returns Ok, so persist_job_result succeeds.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let job = cron::add_agent_job(
            &config,
            TEST_AGENT,
            Some("announce-job".into()),
            crate::cron::Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "deliver this",
            SessionTarget::Isolated,
            None,
            Some(DeliveryConfig {
                mode: "announce".into(),
                channel: Some("telegram".into()),
                to: Some("123456".into()),
                thread_id: None,
                best_effort: false,
            }),
            false,
            None,
            true,
        )
        .unwrap();
        let started = Utc::now();
        let finished = started + ChronoDuration::milliseconds(10);

        let success = persist_job_result(
            &config,
            &job,
            &job.agent_alias,
            true,
            "ok",
            started,
            finished,
        )
        .await;
        assert!(success);

        let updated = cron::get_job(&config, &job.id).unwrap();
        assert!(updated.enabled);
        assert_eq!(updated.last_status.as_deref(), Some("ok"));

        let runs = cron::list_runs(&config, &job.id, 10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "ok");
    }

    #[tokio::test]
    async fn persist_job_result_delivery_failure_best_effort_marks_degraded() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        register_recording_delivery_fn();
        let mut job = cron::add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();
        job.delivery = DeliveryConfig {
            mode: "announce".into(),
            channel: Some("fail-delivery".into()),
            to: Some("123456".into()),
            thread_id: None,
            best_effort: true,
        };
        let started = Utc::now();
        let finished = started + ChronoDuration::milliseconds(10);

        let success = persist_job_result(
            &config,
            &job,
            &job.agent_alias,
            true,
            "ok",
            started,
            finished,
        )
        .await;
        assert!(success);

        let updated = cron::get_job(&config, &job.id).unwrap();
        assert!(updated.enabled);
        assert_eq!(updated.last_status.as_deref(), Some("degraded"));
        assert!(
            updated
                .last_output
                .as_deref()
                .unwrap_or_default()
                .contains("delivery failed:")
        );

        let runs = cron::list_runs(&config, &job.id, 10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "degraded");
    }

    #[tokio::test]
    async fn delivery_failure_classification_preserves_empty_output_evidence() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        register_recording_delivery_fn();
        let mut job = cron::add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();
        job.delivery = DeliveryConfig {
            mode: "announce".into(),
            channel: Some("fail-delivery".into()),
            to: Some("123456".into()),
            thread_id: None,
            best_effort: true,
        };

        let outcome = deliver_and_classify_run_result(
            &config,
            &job,
            true,
            String::new(),
            CronDeliveryContext::Scheduled,
        )
        .await;

        assert!(outcome.success);
        assert_eq!(outcome.status, "degraded");
        assert!(outcome.output.starts_with("delivery failed:"));
    }

    #[tokio::test]
    async fn persist_job_result_at_schedule_without_delete_after_run_is_disabled() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let at = Utc::now() + ChronoDuration::minutes(10);
        let job = cron::add_agent_job(
            &config,
            TEST_AGENT,
            Some("at-no-autodelete".into()),
            crate::cron::Schedule::At { at },
            "Hello",
            SessionTarget::Isolated,
            None,
            None,
            false,
            None,
            true,
        )
        .unwrap();
        assert!(!job.delete_after_run);

        let started = Utc::now();
        let finished = started + ChronoDuration::milliseconds(10);
        let success = persist_job_result(
            &config,
            &job,
            &job.agent_alias,
            true,
            "ok",
            started,
            finished,
        )
        .await;
        assert!(success);

        // After reschedule_after_run, At schedule jobs should be disabled
        // to prevent re-execution with a past next_run timestamp.
        let updated = cron::get_job(&config, &job.id).unwrap();
        assert!(
            !updated.enabled,
            "At schedule job should be disabled after execution via reschedule"
        );
        assert_eq!(updated.last_status.as_deref(), Some("ok"));
    }

    #[tokio::test]
    async fn deliver_if_configured_handles_none_mode() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let job = test_job("echo ok");

        // Default delivery mode is not "announce", so should be a no-op.
        assert_eq!(
            deliver_if_configured(&config, &job, "x").await.unwrap(),
            DeliveryDisposition::NotRequired
        );
    }

    #[tokio::test]
    async fn outcome_triple_separates_execution_from_delivery() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        register_recording_delivery_fn();

        // Execution failure with no delivery configured.
        let job = test_job("echo ok");
        let outcome = deliver_and_classify_run_result(
            &config,
            &job,
            false,
            "boom".to_string(),
            CronDeliveryContext::Scheduled,
        )
        .await;
        assert_eq!(outcome.execution, "error");
        assert_eq!(outcome.delivery, DeliveryDisposition::NotRequired);
        assert_eq!(outcome.status, "error");

        // Success with no delivery configured.
        let outcome = deliver_and_classify_run_result(
            &config,
            &job,
            true,
            "fine".to_string(),
            CronDeliveryContext::Scheduled,
        )
        .await;
        assert_eq!(outcome.execution, "ok");
        assert_eq!(outcome.delivery, DeliveryDisposition::NotRequired);
        assert_eq!(outcome.status, "ok");

        // Best-effort delivery failure downgrades the rollup, never the
        // execution axis.
        let mut job = test_job("echo ok");
        job.delivery = DeliveryConfig {
            mode: "announce".into(),
            channel: Some("fail-delivery".into()),
            to: Some("123456".into()),
            thread_id: None,
            best_effort: true,
        };
        let outcome = deliver_and_classify_run_result(
            &config,
            &job,
            true,
            "fine".to_string(),
            CronDeliveryContext::Scheduled,
        )
        .await;
        assert!(outcome.success);
        assert_eq!(outcome.execution, "ok");
        assert_eq!(outcome.delivery, DeliveryDisposition::Failed);
        assert_eq!(outcome.status, "degraded");

        // Required delivery failure downgrades the rollup to error and
        // flips success, but the execution axis still records the turn's
        // own completion.
        job.delivery.best_effort = false;
        let outcome = deliver_and_classify_run_result(
            &config,
            &job,
            true,
            "fine".to_string(),
            CronDeliveryContext::Scheduled,
        )
        .await;
        assert!(!outcome.success);
        assert_eq!(outcome.execution, "ok");
        assert_eq!(outcome.delivery, DeliveryDisposition::Failed);
        assert_eq!(outcome.status, "error");

        // A NO_REPLY sentinel withholds a configured delivery: skipped, not
        // failed and not delivered.
        job.delivery.best_effort = true;
        let outcome = deliver_and_classify_run_result(
            &config,
            &job,
            true,
            "NO_REPLY".to_string(),
            CronDeliveryContext::Scheduled,
        )
        .await;
        assert!(outcome.success);
        assert_eq!(outcome.execution, "ok");
        assert_eq!(outcome.delivery, DeliveryDisposition::Skipped);
        assert_eq!(outcome.status, "ok");
    }

    #[tokio::test]
    async fn persisted_runs_carry_the_outcome_triple() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        register_recording_delivery_fn();
        let mut job = cron::add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();
        job.delivery = DeliveryConfig {
            mode: "announce".into(),
            channel: Some("fail-delivery".into()),
            to: Some("123456".into()),
            thread_id: None,
            best_effort: true,
        };
        let started = Utc::now();
        let finished = started + ChronoDuration::milliseconds(10);

        let success = persist_job_result(
            &config,
            &job,
            &job.agent_alias,
            true,
            "ok",
            started,
            finished,
        )
        .await;
        assert!(success);

        let runs = cron::list_runs(&config, &job.id, 10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "degraded");
        assert_eq!(runs[0].execution.as_deref(), Some("ok"));
        assert_eq!(runs[0].delivery.as_deref(), Some("failed"));
        assert_eq!(runs[0].persistence.as_deref(), Some("not_bound"));
        assert_eq!(
            runs[0].principal,
            Some(zeroclaw_api::ingress::InternalPrincipal::Cron {
                job_id: job.id.clone(),
                job_name: job.name.clone(),
            })
        );
        assert_eq!(
            runs[0].executing_agent.as_deref(),
            Some(job.agent_alias.as_str())
        );
    }

    #[test]
    fn rollup_status_is_the_single_derivation_of_the_triple() {
        // The full matrix: status is a pure function of execution, delivery,
        // and the best-effort policy — matching the classifier's behavior
        // exactly (verified end-to-end by the outcome-triple test above).
        use DeliveryDisposition as D;
        for (execution, delivery, best_effort, expected) in [
            ("ok", D::NotRequired, false, "ok"),
            ("ok", D::NotRequired, true, "ok"),
            ("ok", D::Delivered, false, "ok"),
            ("ok", D::Skipped, true, "ok"),
            ("ok", D::Failed, true, "degraded"),
            ("ok", D::Failed, false, "error"),
            ("error", D::NotRequired, false, "error"),
            ("error", D::Failed, true, "error"),
            ("error", D::Failed, false, "error"),
            ("error", D::Delivered, true, "error"),
        ] {
            assert_eq!(
                rollup_status(execution, delivery, best_effort),
                expected,
                "({execution}, {delivery:?}, best_effort={best_effort})"
            );
        }
    }

    static DELIVERED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static DELIVERY_ENTERED: tokio::sync::Notify = tokio::sync::Notify::const_new();
    static DELIVERY_RELEASE: tokio::sync::Notify = tokio::sync::Notify::const_new();
    static ABORT_DELIVERY_ENTERED: tokio::sync::Notify = tokio::sync::Notify::const_new();
    static MANUAL_ABORT_DELIVERY_ENTERED: tokio::sync::Notify = tokio::sync::Notify::const_new();
    static CONTEXT_FAILURES_DELIVERED: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);
    const CONTEXT_FAILURE_CHANNEL: &str = "context-failure-delivery";

    /// Channel name the recorder counts. Used only by the suppression test.
    const COUNT_CHANNEL: &str = "count-delivery";

    fn register_recording_delivery_fn() {
        // Idempotent: register_delivery_fn is a no-op once the OnceLock is set,
        // so repeated calls across tests are safe and the first writer wins. The
        // handler honours the `fail-delivery` failure contract used by the
        // delivery-classification tests so it composes regardless of order.
        register_delivery_fn(Box::new(|_config, channel, _target, _thread, output| {
            Box::pin(async move {
                if channel == "aborted-manual-delivery" {
                    MANUAL_ABORT_DELIVERY_ENTERED.notify_one();
                    std::future::pending::<()>().await;
                }
                if channel == "aborted-claim-delivery" {
                    ABORT_DELIVERY_ENTERED.notify_one();
                    std::future::pending::<()>().await;
                }
                if channel == "paused-admission-delivery" {
                    DELIVERY_ENTERED.notify_one();
                    DELIVERY_RELEASE.notified().await;
                }
                if channel == "fail-delivery" {
                    anyhow::bail!("synthetic delivery failure");
                }
                if channel == COUNT_CHANNEL {
                    DELIVERED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                if channel == CONTEXT_FAILURE_CHANNEL {
                    assert_eq!(
                        output,
                        crate::i18n::get_required_cli_string("turn-context-window-exceeded-error")
                    );
                    CONTEXT_FAILURES_DELIVERED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                Ok(())
            })
        }));
    }

    #[tokio::test]
    async fn cron_admission_survives_delivery_until_run_history_is_persisted() {
        register_recording_delivery_fn();
        for manual in [false, true] {
            let tmp = TempDir::new().unwrap();
            let config = test_config(&tmp).await;
            let mut job =
                cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo admitted").unwrap();
            job.delivery = DeliveryConfig {
                mode: "announce".into(),
                channel: Some("paused-admission-delivery".into()),
                to: Some("local-test".into()),
                thread_id: None,
                best_effort: false,
            };
            job = cron::update_job(
                &config,
                &job.id,
                cron::CronJobPatch {
                    delivery: Some(job.delivery.clone()),
                    ..Default::default()
                },
            )
            .unwrap();
            let authority = zeroclaw_kernel::LiveConfigAuthority::new(config.clone());
            let lifecycle = authority.agent_lifecycle();
            let selection = authority.execution_capability().capture_selection();
            let run_config = config.clone();
            let run_job = job.clone();
            if !manual {
                assert!(claim_job(&config, &job.id, Utc::now()).unwrap());
            }
            let task = zeroclaw_spawn::spawn!(async move {
                if manual {
                    let result = run_manual_job_with_selection(
                        &run_config,
                        &run_job,
                        CronDeliveryContext::RpcManual,
                        &None,
                        Some(selection),
                    )
                    .await;
                    assert!(result.success, "{}", result.output);
                } else {
                    process_due_jobs(
                        &run_config,
                        vec![run_job],
                        "admission-delivery",
                        &None,
                        Some(selection),
                    )
                    .await;
                }
            });
            tokio::time::timeout(Duration::from_secs(5), DELIVERY_ENTERED.notified())
                .await
                .unwrap();
            drop(authority);
            assert!(matches!(
                lifecycle.begin_delete(TEST_AGENT),
                Err(crate::live_config_authority::AgentDeleteBlocker::ActiveTurns { .. })
            ));
            assert!(cron::list_runs(&config, &job.id, 10).unwrap().is_empty());
            DELIVERY_RELEASE.notify_one();
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(cron::list_runs(&config, &job.id, 10).unwrap().len(), 1);
            assert!(lifecycle.begin_delete(TEST_AGENT).is_ok());
        }
    }

    fn announce_job() -> CronJob {
        let mut job = test_job("echo ok");
        job.delivery = DeliveryConfig {
            mode: "announce".to_string(),
            channel: Some(COUNT_CHANNEL.to_string()),
            to: Some("chat-id".to_string()),
            thread_id: None,
            best_effort: true,
        };
        job
    }

    #[tokio::test]
    async fn deliver_if_configured_suppresses_no_reply_but_delivers_real_and_failure() {
        register_recording_delivery_fn();
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let job = announce_job();
        use std::sync::atomic::Ordering::SeqCst;

        // Quiet sentinel forms must NOT trigger delivery.
        for quiet in [
            "NO_REPLY",
            "NO_REPLY: nothing to report",
            "NO_REPLY[INFO]: healthy",
        ] {
            let before = DELIVERED.load(SeqCst);
            deliver_if_configured(&config, &job, quiet).await.unwrap();
            assert_eq!(
                DELIVERED.load(SeqCst),
                before,
                "quiet sentinel {quiet:?} must be suppressed (no delivery)"
            );
        }

        // Real content must be delivered.
        let before = DELIVERED.load(SeqCst);
        deliver_if_configured(&config, &job, "All systems nominal")
            .await
            .unwrap();
        assert_eq!(
            DELIVERED.load(SeqCst),
            before + 1,
            "real content must be delivered"
        );

        // Failure / refusal kinds must be delivered (operator-visible).
        for visible in [
            "NO_REPLY[FAIL]: database check timed out",
            "NO_REPLY[REFUSE]: policy prevented the check",
        ] {
            let before = DELIVERED.load(SeqCst);
            deliver_if_configured(&config, &job, visible).await.unwrap();
            assert_eq!(
                DELIVERED.load(SeqCst),
                before + 1,
                "failure/refusal kind {visible:?} must be delivered, not suppressed"
            );
        }
    }

    #[test]
    fn heartbeat_announce_decision_matches_worker_behavior() {
        // NO_REPLY heartbeat: suppressed.
        assert!(!announce_delivery_decision("NO_REPLY").should_deliver());
        assert!(!announce_delivery_decision("NO_REPLY[INFO]: all good").should_deliver());
        // Non-sentinel heartbeat output: delivered.
        assert!(announce_delivery_decision("disk usage 42%").should_deliver());
        // Empty-output fallback string the worker builds: must deliver.
        assert!(
            announce_delivery_decision("💓 heartbeat task completed: db health").should_deliver(),
            "the empty-output heartbeat fallback must never be mistaken for a sentinel"
        );
        // Failure/refusal kinds: delivered (operator-visible).
        assert!(announce_delivery_decision("NO_REPLY[FAIL]: db timed out").should_deliver());
        assert!(announce_delivery_decision("NO_REPLY[REFUSE]: blocked by policy").should_deliver());
    }

    #[tokio::test]
    async fn deliver_announcement_returns_ok_when_no_handler_registered() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        // No registered handler is a runtime-level state, not a delivery
        // failure. The caller (persist_job_result) should record the job
        // execution as successful; the missing handler is logged via
        // tracing::warn for operator visibility.
        deliver_announcement(&config, "telegram", "chat-id", None, "payload")
            .await
            .expect("missing delivery handler should be Ok with a warn log");
    }

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn build_cron_shell_command_uses_configured_runtime() {
        let config = Config::default();
        let workspace = std::env::temp_dir();
        let cmd = build_configured_shell_command(&config, "echo cron-test", &workspace).unwrap();
        let selected = zeroclaw_config::platform::native::default_shell();
        let expected =
            zeroclaw_config::platform::resolve_executable(std::ffi::OsStr::new(&selected)).unwrap();
        let debug = format!("{cmd:?}");
        assert!(debug.contains("echo cron-test"));
        assert_eq!(
            cmd.as_std().get_program(),
            expected.as_os_str(),
            "cron should resolve platform default {selected:?} to an absolute shell path"
        );
        // Must NOT use login shell (-l) — login shells load full profile
        // and are slow/unpredictable for cron jobs.
        assert!(
            !debug.contains("\"-lc\""),
            "must not use login shell: {debug}"
        );
    }

    #[tokio::test]
    #[cfg(not(target_os = "windows"))]
    async fn build_cron_shell_command_executes_successfully() {
        let config = Config::default();
        let workspace = std::env::temp_dir();
        let mut cmd = build_configured_shell_command(&config, "echo cron-ok", &workspace).unwrap();
        let output = cmd.output().await.unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("cron-ok"));
    }

    #[tokio::test]
    #[cfg(all(unix, not(target_os = "android")))]
    async fn build_cron_shell_command_executes_with_custom_native_shell() {
        let tmp = TempDir::new().unwrap();
        let shim = tmp.path().join("cron-shell-shim");
        // Avoid writing an executable after the test process is multithreaded:
        // a concurrently forked child can inherit the write descriptor and
        // make the subsequent exec fail with ETXTBSY.
        let shell = which::which("sh").unwrap();
        std::os::unix::fs::symlink(shell, &shim).unwrap();

        let mut config = Config::default();
        config.runtime.shell = Some(shim.to_string_lossy().into_owned());
        let mut cmd = build_configured_shell_command(
            &config,
            "printf 'CUSTOM_SHELL:%s\\n' \"$0\"",
            tmp.path(),
        )
        .unwrap();
        assert_eq!(
            cmd.as_std().get_program(),
            shim.canonicalize().unwrap().as_os_str()
        );
        let output = cmd.output().await.unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);

        assert!(output.status.success());
        assert_eq!(stdout.trim(), format!("CUSTOM_SHELL:{}", shim.display()));
    }

    #[test]
    fn build_cron_shell_command_preserves_docker_runtime_boundary() {
        let mut config = Config::default();
        config.runtime.kind = RuntimeKind::Docker;
        config.runtime.docker.image = "alpine:3.20".into();
        config.runtime.docker.network = "none".into();
        config.runtime.docker.mount_workspace = false;

        #[cfg(unix)]
        let launcher_dir = tempfile::tempdir().expect("launcher tempdir");
        #[cfg(unix)]
        let (runtime, expected) = {
            use std::os::unix::fs::PermissionsExt;

            let launcher = launcher_dir.path().join("docker");
            std::fs::write(&launcher, "#!/bin/sh\n").expect("write Docker launcher");
            std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755))
                .expect("make Docker launcher executable");
            let path = std::env::join_paths([launcher_dir.path()]).expect("launcher PATH");
            let runtime =
                crate::platform::create_runtime_with_path(&config.runtime, Some(path.as_os_str()))
                    .expect("Docker runtime");
            (
                runtime,
                launcher.canonicalize().expect("canonical launcher"),
            )
        };
        #[cfg(not(unix))]
        let (runtime, expected) = (
            crate::platform::create_runtime(&config.runtime).expect("Docker runtime"),
            std::path::PathBuf::from("docker"),
        );

        let cmd = runtime
            .build_shell_command("echo cron-docker", &std::env::temp_dir())
            .unwrap();
        let debug = format!("{cmd:?}");

        assert_eq!(cmd.as_std().get_program(), expected.as_os_str(), "{debug}");
        assert!(debug.contains("\"run\""), "{debug}");
        assert!(debug.contains("\"--network\""), "{debug}");
        assert!(debug.contains("\"none\""), "{debug}");
        assert!(debug.contains("\"alpine:3.20\""), "{debug}");
        assert!(
            debug.contains("\"sh\" \"-c\" \"echo cron-docker\""),
            "{debug}"
        );
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn build_cron_shell_command_uses_configured_powershell() {
        let mut config = Config::default();
        config.runtime.shell = Some("powershell".into());
        let workspace = std::env::temp_dir();
        let cmd =
            build_configured_shell_command(&config, "Write-Output cron-ok", &workspace).unwrap();
        let debug = format!("{cmd:?}");
        assert!(debug.contains("powershell"));
        assert!(debug.contains("-Command"));
        assert!(!debug.contains("cmd.exe"));
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn cron_powershell_policy_accepts_read_only_and_rejects_expressions() {
        let mut config = Config::default();
        config.runtime.shell = Some("powershell".into());
        // PowerShell-only command names are deliberately absent from the
        // cross-dialect default allowlist (see
        // `docs/book/src/security/sandboxing.md`): an operator opts into the
        // cmdlets they need. Grant both documented spellings so the assertions
        // below exercise the PowerShell grammar rather than the allowlist.
        let security = SecurityPolicy {
            allowed_commands: vec!["Write-Output".into(), "echo".into()],
            ..SecurityPolicy::default()
        };
        let runtime = crate::platform::create_runtime(&config.runtime).unwrap();

        crate::cron::validate_shell_command_with_security(
            runtime.as_ref(),
            &security,
            "Write-Output $PSHOME",
            false,
        )
        .expect("documented read-only PowerShell command should pass");
        assert!(
            crate::cron::validate_shell_command_with_security(
                runtime.as_ref(),
                &security,
                "echo ([System.IO.File]::Delete('important.txt'))",
                false,
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn catch_up_queries_all_overdue_jobs_ignoring_max_tasks() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config.scheduler.max_tasks = 1; // limit normal polling to 1

        // Create 3 jobs with "every minute" schedule
        for i in 0..3 {
            let _ = cron::add_job(
                &config,
                "test-agent",
                "* * * * *",
                &format!("echo catchup-{i}"),
            )
            .unwrap();
        }

        // Verify normal due_jobs is limited to max_tasks=1
        let far_future = Utc::now() + ChronoDuration::days(1);
        let due = cron::due_jobs(&config, far_future).unwrap();
        assert_eq!(due.len(), 1, "due_jobs must respect max_tasks");

        // all_overdue_jobs ignores the limit
        let overdue = cron::all_overdue_jobs(&config, far_future).unwrap();
        assert_eq!(overdue.len(), 3, "all_overdue_jobs must return all");
    }

    // scan_and_redact_output tests moved to zeroclaw-channels orchestrator

    // ── Broadcast / EventBroadcast tests ─────────────────────────────

    #[tokio::test]
    async fn broadcast_sends_cron_result_on_success() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        let job = test_job("echo broadcast-ok");
        // Bind the synthetic test job to test-agent so process_due_jobs's
        // owning-agent lookup succeeds (jobs without an owner are skipped).
        config
            .agents
            .get_mut("test-agent")
            .unwrap()
            .cron_jobs
            .push(job.id.clone());
        let component = unique_component("broadcast-ok");

        let (tx, mut rx) = tokio::sync::broadcast::channel::<serde_json::Value>(16);
        let event_tx: EventBroadcast = Some(tx);

        process_due_jobs(&config, vec![job], &component, &event_tx, None).await;

        let event = rx.try_recv().expect("should receive a broadcast event");
        assert_eq!(event["type"], "cron_result");
        assert_eq!(event["job_id"], "test-job");
        assert_eq!(event["success"], true);
        assert!(event["output"].as_str().unwrap().contains("broadcast-ok"));
        assert!(event["timestamp"].as_str().is_some());
    }

    #[tokio::test]
    #[cfg(not(target_os = "windows"))]
    async fn broadcast_withholds_quiet_no_reply_results() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        let mut quiet = test_job("echo NO_REPLY");
        quiet.id = "quiet".into();
        let mut failed = test_job("echo 'NO_REPLY[FAIL]: database check timed out'");
        failed.id = "failed".into();
        for job in [&mut quiet, &mut failed] {
            job.shell_output_format = CronShellOutputFormat::Raw;
            config
                .agents
                .get_mut(TEST_AGENT)
                .unwrap()
                .cron_jobs
                .push(job.id.clone());
        }
        let component = unique_component("broadcast-quiet");

        let (tx, mut rx) = tokio::sync::broadcast::channel::<serde_json::Value>(16);
        let event_tx: EventBroadcast = Some(tx);

        process_due_jobs(&config, vec![quiet, failed], &component, &event_tx, None).await;

        let event = rx.try_recv().expect("the FAIL result should be broadcast");
        assert_eq!(event["job_id"], "failed");
        assert_eq!(event["output"], "NO_REPLY[FAIL]: database check timed out");
        assert!(
            matches!(
                rx.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ),
            "the quiet result must not be broadcast"
        );
    }

    #[tokio::test]
    async fn broadcast_sends_cron_result_on_failure() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        let job = test_job("ls definitely_missing_file_for_broadcast_fail_test");
        config
            .agents
            .get_mut("test-agent")
            .unwrap()
            .cron_jobs
            .push(job.id.clone());
        let component = unique_component("broadcast-fail");

        let (tx, mut rx) = tokio::sync::broadcast::channel::<serde_json::Value>(16);
        let event_tx: EventBroadcast = Some(tx);

        process_due_jobs(&config, vec![job], &component, &event_tx, None).await;

        let event = rx.try_recv().expect("should receive a broadcast event");
        assert_eq!(event["type"], "cron_result");
        assert_eq!(event["job_id"], "test-job");
        assert_eq!(event["success"], false);
        assert!(event["timestamp"].as_str().is_some());
    }

    #[tokio::test]
    async fn claim_due_jobs_skips_in_flight_job() {
        // once a due job is claimed for execution, a
        // subsequent selection pass must not pick it up again until the prior
        // run releases it — otherwise a job that runs longer than the poll
        // interval is launched repeatedly.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let job = cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo ok").unwrap();

        let claimed = claim_due_jobs(&config, vec![job.clone()]);
        assert_eq!(claimed.len(), 1, "first selection claims the job");

        let claimed_again = claim_due_jobs(&config, vec![job.clone()]);
        assert!(
            claimed_again.is_empty(),
            "an in-flight job must be skipped by the next selection pass"
        );

        drop(claimed);
        let after_release = claim_due_jobs(&config, vec![job]);
        assert_eq!(
            after_release.len(),
            1,
            "after release the job is selectable again"
        );
    }

    #[tokio::test]
    async fn queued_claim_drop_releases_and_stale_drop_cannot_clear_replacement() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let job = cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo ok").unwrap();
        let first = claim_due_jobs(&config, vec![job.clone()]).pop().unwrap();
        assert_eq!(clear_stale_locks(&config).unwrap(), 0);
        let token = first.token.as_ref().unwrap().clone();
        assert!(release_job_for_token(&config, &job.id, &token).unwrap());
        let second = claim_due_jobs(&config, vec![job.clone()]).pop().unwrap();
        drop(first);
        assert!(
            claim_due_jobs(&config, vec![job.clone()]).is_empty(),
            "stale guard cleared a replacement"
        );
        drop(second);
        assert_eq!(claim_due_jobs(&config, vec![job]).len(), 1);
    }

    #[tokio::test]
    async fn failed_queued_release_is_recovered_without_clearing_live_work() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let stale = cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo stale").unwrap();
        let live = cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo live").unwrap();
        let stale_claim = claim_due_jobs(&config, vec![stale.clone()]).pop().unwrap();
        let live_claim = claim_due_jobs(&config, vec![live.clone()]).pop().unwrap();
        crate::store::force_release_failure_for_tests(&config, true);
        drop(stale_claim);
        crate::store::force_release_failure_for_tests(&config, false);
        assert_eq!(clear_stale_locks(&config).unwrap(), 1);
        assert!(claim_due_jobs(&config, vec![live]).is_empty());
        assert_eq!(claim_due_jobs(&config, vec![stale]).len(), 1);
        drop(live_claim);
    }

    #[tokio::test]
    async fn operator_manual_trigger_refuses_a_live_scheduled_claim() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let job = cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo no-overlap").unwrap();
        let scheduled = claim_due_jobs(&config, vec![job.clone()]);
        assert_eq!(scheduled.len(), 1);
        for context in [
            CronDeliveryContext::GatewayManual,
            CronDeliveryContext::RpcManual,
        ] {
            let (tx, mut events) = tokio::sync::broadcast::channel(4);
            let result = run_manual_job(&config, &job, context, &Some(tx)).await;
            assert!(!result.success);
            assert_eq!(
                result.output,
                crate::i18n::get_required_cli_string_with_args(
                    "cron-manual-unavailable",
                    &[("id", &job.id)]
                )
            );
            assert!(cron::list_runs(&config, &job.id, 10).unwrap().is_empty());
            assert!(events.try_recv().is_err());
            assert!(claim_due_jobs(&config, vec![job.clone()]).is_empty());
        }
        drop(scheduled);
        assert_eq!(claim_due_jobs(&config, vec![job]).len(), 1);
    }

    #[tokio::test]
    async fn scheduled_dispatch_refuses_an_active_manual_trigger() {
        register_recording_delivery_fn();
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let mut job = cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo manual").unwrap();
        job.delivery = DeliveryConfig {
            mode: "announce".into(),
            channel: Some("aborted-manual-delivery".into()),
            to: Some("local-test".into()),
            thread_id: None,
            best_effort: false,
        };
        job = cron::update_job(
            &config,
            &job.id,
            cron::CronJobPatch {
                delivery: Some(job.delivery.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let active_job = job.clone();
        let run_config = config.clone();
        let task = zeroclaw_spawn::spawn!(async move {
            run_manual_job(
                &run_config,
                &active_job,
                CronDeliveryContext::RpcManual,
                &None,
            )
            .await
        });
        tokio::time::timeout(
            Duration::from_secs(5),
            MANUAL_ABORT_DELIVERY_ENTERED.notified(),
        )
        .await
        .unwrap();
        assert!(claim_due_jobs(&config, vec![job.clone()]).is_empty());
        task.abort();
        assert!(matches!(task.await, Err(error) if error.is_cancelled()));
        assert!(
            claim_due_jobs(&config, vec![job.clone()]).is_empty(),
            "cancelled manual effects remain uncertain"
        );
        assert_eq!(clear_stale_locks(&config).unwrap(), 0);
    }

    #[tokio::test]
    async fn cancelling_active_execution_retains_claim_until_process_restart() {
        register_recording_delivery_fn();
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config.scheduler.max_concurrent = 1;
        let mut job = cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo admitted").unwrap();
        let queued = cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo queued").unwrap();
        job.delivery = DeliveryConfig {
            mode: "announce".into(),
            channel: Some("aborted-claim-delivery".into()),
            to: Some("local-test".into()),
            thread_id: None,
            best_effort: false,
        };
        job = cron::update_job(
            &config,
            &job.id,
            cron::CronJobPatch {
                delivery: Some(job.delivery.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let claims = claim_due_jobs(&config, vec![job.clone(), queued.clone()]);
        assert_eq!(claims.len(), 2);
        let token = claims[0].token.as_ref().unwrap().clone();
        let run_config = config.clone();
        let task = zeroclaw_spawn::spawn!(async move {
            super::process_due_jobs(&run_config, claims, "aborted-cron", &None, None).await;
        });
        tokio::time::timeout(Duration::from_secs(5), ABORT_DELIVERY_ENTERED.notified())
            .await
            .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(
            clear_stale_locks(&config).unwrap(),
            0,
            "same-process recovery must preserve uncertain execution"
        );
        assert!(claim_due_jobs(&config, vec![job.clone()]).is_empty());
        let queued_claim = claim_due_jobs(&config, vec![queued]);
        assert_eq!(
            queued_claim.len(),
            1,
            "aborting the batch must release jobs not yet polled"
        );
        drop(queued_claim);
        // Simulate a new process, whose live registry does not contain this token.
        finish_agent_claim(&config, &job.id, &token);
        assert_eq!(clear_stale_locks(&config).unwrap(), 1);
        assert_eq!(claim_due_jobs(&config, vec![job]).len(), 1);
    }

    #[tokio::test]
    async fn process_due_jobs_releases_lock_for_skipped_orphan_job() {
        // A job claimed for execution but then skipped by process_due_jobs (here
        // an orphan with no owning agent) must have its in-flight lock released,
        // so it is retried on the next poll instead of being wedged out of
        // due_jobs until restart
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        // Insert a real, claimable DB row under a configured agent, then drive
        // process_due_jobs with an in-memory view whose agent_alias is cleared.
        // With an empty alias and an id bound to no [agents.<x>].cron_jobs list,
        // resolve_owning_agent returns None, so the job is skipped as an orphan.
        let job = cron::add_job(&config, TEST_AGENT, "* * * * *", "echo orphan").unwrap();
        let mut claimed = claim_due_jobs(&config, vec![job.clone()]);
        assert_eq!(claimed.len(), 1);
        let orphan = CronJob {
            agent_alias: String::new(),
            ..job.clone()
        };

        claimed[0].job = orphan;
        super::process_due_jobs(&config, claimed, &unique_component("orphan"), &None, None).await;

        assert!(
            cron::claim_job(&config, &job.id, Utc::now()).unwrap(),
            "a skipped orphan job's in-flight lock must be released, not leaked"
        );
    }

    /// Claim `ids` for an enabled agent that is fully executable (risk and
    /// runtime profiles present), so a refusal can only come from ownership.
    fn claim_with_profiles(config: &mut Config, alias: &str, ids: &[&str]) {
        crate::store::claim_job_in_config(config, alias, true, ids);
        config
            .risk_profiles
            .entry(alias.to_string())
            .or_default()
            .allowed_commands = vec!["echo".into()];
        config.runtime_profiles.insert(
            alias.to_string(),
            zeroclaw_config::schema::RuntimeProfileConfig::default(),
        );
    }

    #[tokio::test]
    async fn contested_config_only_job_is_not_executed_by_either_claimant() {
        // A legacy job (empty stored alias) claimed by TWO fully executable
        // enabled agents is unowned for cleanup; execution must agree on every
        // path: selection never offers it (so it is never claimed and cannot
        // spin), the defensive guard refuses it, the manual path refuses it,
        // and no run record exists under either identity.
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        let job = cron::add_job(&config, TEST_AGENT, "* * * * *", "echo contested").unwrap();
        claim_with_profiles(&mut config, "agent-a", &[&job.id]);
        claim_with_profiles(&mut config, "agent-b", &[&job.id]);
        let contested = CronJob {
            agent_alias: String::new(),
            ..job.clone()
        };
        assert!(
            resolve_owning_agent(&config, &contested).is_none(),
            "two enabled claimants must resolve to no owner"
        );

        // Selection: make the stored row legacy-shaped and overdue.
        crate::store::with_initialized_connection_for_test(&config, |conn| {
            conn.execute(
                "UPDATE cron_jobs SET agent_alias = '', next_run = '2000-01-01T00:00:00Z' WHERE id = ?1",
                [&job.id],
            )
            .map_err(anyhow::Error::from)?;
            Ok(())
        })
        .unwrap();
        let due = cron::due_jobs(&config, Utc::now()).unwrap();
        assert!(
            due.iter().all(|j| j.id != job.id),
            "selection must not offer a contested job: {due:?}"
        );
        assert!(
            cron::claim_job(&config, &job.id, Utc::now()).unwrap(),
            "selection must not have claimed the contested job"
        );
        cron::release_job(&config, &job.id).unwrap();

        // Defensive guard in process_due_jobs for jobs handed in directly.
        let claimed = claim_due_jobs(&config, vec![contested.clone()]);
        assert_eq!(claimed.len(), 1);
        super::process_due_jobs(
            &config,
            claimed,
            &unique_component("contested"),
            &None,
            None,
        )
        .await;
        assert!(
            cron::claim_job(&config, &job.id, Utc::now()).unwrap(),
            "the guard must release the lock it was handed"
        );
        cron::release_job(&config, &job.id).unwrap();

        // Manual path: refused, and no owner-less run row is written.
        let result =
            run_manual_job(&config, &contested, CronDeliveryContext::RpcManual, &None).await;
        assert!(!result.success, "{}", result.output);
        assert!(
            result.output.contains("no single owning agent"),
            "{}",
            result.output
        );
        assert!(
            cron::list_runs(&config, &job.id, 10).unwrap().is_empty(),
            "no run may be recorded under any claimant"
        );
        let after = cron::get_job(&config, &job.id).unwrap();
        assert_eq!(
            after.last_status.as_deref(),
            Some("error"),
            "refusal is visible on the job"
        );
        assert!(
            after
                .last_output
                .unwrap_or_default()
                .contains("no single owning agent")
        );
    }

    #[tokio::test]
    async fn sole_config_claimant_executes_a_legacy_job_under_its_identity() {
        // Positive control for the unique-claimant fallback: one enabled
        // claimant, an empty stored alias, and the job actually runs — the
        // run is recorded under that claimant as executing agent.
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp).await;
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .allowed_commands = vec!["echo".into()];
        let job = cron::add_job(&config, TEST_AGENT, "* * * * *", "echo owned").unwrap();
        config
            .agents
            .get_mut(TEST_AGENT)
            .expect("fixture agent")
            .cron_jobs
            .push(job.id.clone());
        let legacy = CronJob {
            agent_alias: String::new(),
            ..job.clone()
        };
        assert_eq!(resolve_owning_agent(&config, &legacy), Some(TEST_AGENT));

        assert!(cron::claim_job(&config, &job.id, Utc::now()).unwrap());
        process_due_jobs(
            &config,
            vec![legacy],
            &unique_component("sole"),
            &None,
            None,
        )
        .await;

        let runs = cron::list_runs(&config, &job.id, 10).unwrap();
        assert_eq!(
            runs.len(),
            1,
            "the sole claimant must execute the job: {runs:?}"
        );
        assert_eq!(runs[0].executing_agent.as_deref(), Some(TEST_AGENT));
    }

    #[tokio::test]
    async fn broadcast_none_skips_without_error() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let job = test_job("echo no-broadcast");
        let component = unique_component("broadcast-none");

        // event_tx = None — should complete without panic.
        process_due_jobs(&config, vec![job], &component, &None, None).await;
    }

    #[tokio::test]
    async fn broadcast_handles_no_subscribers() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let job = test_job("echo no-subscribers");
        let component = unique_component("broadcast-no-sub");

        let (tx, _) = tokio::sync::broadcast::channel::<serde_json::Value>(16);
        // Drop the only receiver immediately — `let _ = tx.send(...)` in
        // process_due_jobs must not panic when there are no subscribers.
        let event_tx: EventBroadcast = Some(tx);

        process_due_jobs(&config, vec![job], &component, &event_tx, None).await;
        // If we got here without panic, the test passes.
    }
}
