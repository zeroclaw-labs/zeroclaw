use crate::types::persistence_ties_output;
use crate::{
    CronJob, CronJobPatch, CronRun, DeliveryConfig, JobType, Schedule, SessionTarget,
    next_run_for_schedule, schedule_cron_expression, validate_delivery_config, validate_schedule,
};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::{LazyLock, Mutex, OnceLock};
use uuid::Uuid;
use zeroclaw_api::conversation_binding::ConversationBinding;
use zeroclaw_config::schema::{Config, CronShellOutputFormat};

const MAX_CRON_OUTPUT_BYTES: usize = 16 * 1024;

thread_local! {
    /// End of the current connection preparation's lock wait window, read by
    /// [`wait_within_preparation_window`]. Set only while
    /// `initialize_schema` runs on this thread.
    static PREPARATION_DEADLINE: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}

#[cfg(any(test, feature = "test-util"))]
thread_local! {
    static PATCH_WRITER_ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static PATCH_WRITER_WAIT: std::cell::RefCell<Option<std::sync::mpsc::Sender<()>>> = const { std::cell::RefCell::new(None) };
}

/// Notify only on the worker thread's first SQLite busy callback while
/// acquiring a patch transaction, not while opening or initializing the store.
#[cfg(any(test, feature = "test-util"))]
pub fn notify_patch_writer_wait_for_test(sender: std::sync::mpsc::Sender<()>) {
    PATCH_WRITER_WAIT.set(Some(sender));
}
const TRUNCATED_OUTPUT_MARKER: &str = "\n...[truncated]";

static CRON_PROCESS_LOCK_OWNER: OnceLock<String> = OnceLock::new();

// A process-owned token is only safe to preserve during startup recovery while
// its owning guard is alive or execution may still have external effects. The
// database cannot represent that distinction, so the process-local set is the
// authority for preserving a claim during same-process recovery.
static LIVE_AGENT_CLAIM_TOKENS: LazyLock<Mutex<HashSet<(std::path::PathBuf, String, String)>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

#[cfg(any(test, feature = "test-util"))]
static FORCED_RELEASE_FAILURES: LazyLock<Mutex<HashSet<std::path::PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

fn cron_process_lock_owner() -> &'static str {
    CRON_PROCESS_LOCK_OWNER.get_or_init(|| Uuid::new_v4().to_string())
}

fn new_agent_lock_token() -> String {
    format!("{}:{}", cron_process_lock_owner(), Uuid::new_v4())
}

fn register_live_agent_claim(config: &Config, job_id: &str, lock_token: &str) {
    let mut claims = LIVE_AGENT_CLAIM_TOKENS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    claims.insert((
        cron_db_path(config),
        job_id.to_string(),
        lock_token.to_string(),
    ));
}

pub fn finish_agent_claim(config: &Config, job_id: &str, lock_token: &str) {
    let mut claims = LIVE_AGENT_CLAIM_TOKENS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    claims.remove(&(
        cron_db_path(config),
        job_id.to_string(),
        lock_token.to_string(),
    ));
}

#[cfg(any(test, feature = "test-util"))]
pub fn force_release_failure_for_tests(config: &Config, enabled: bool) {
    let mut failures = FORCED_RELEASE_FAILURES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let db_path = cron_db_path(config);
    if enabled {
        failures.insert(db_path);
    } else {
        failures.remove(&db_path);
    }
}

#[cfg(any(test, feature = "test-util"))]
fn should_force_release_failure(config: &Config) -> bool {
    FORCED_RELEASE_FAILURES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&cron_db_path(config))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunCompletionAction {
    Reschedule,
    Disable,
    Delete,
}

#[cfg(any(test, feature = "test-util"))]
static WRITE_CONNECTION_COUNTS_FOR_TESTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, usize>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

#[cfg(any(test, feature = "test-util"))]
pub fn reset_write_connection_count_for_tests(config: &Config) {
    let mut counts = WRITE_CONNECTION_COUNTS_FOR_TESTS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    counts.insert(cron_db_path(config), 0);
}

#[cfg(any(test, feature = "test-util"))]
pub fn write_connection_count_for_tests(config: &Config) -> usize {
    let counts = WRITE_CONNECTION_COUNTS_FOR_TESTS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    counts.get(&cron_db_path(config)).copied().unwrap_or(0)
}

#[cfg(test)]
pub fn add_job(
    config: &Config,
    agent_alias: &str,
    expression: &str,
    command: &str,
) -> Result<CronJob> {
    let schedule = Schedule::Cron {
        expr: expression.to_string(),
        tz: None,
    };
    add_shell_job(config, agent_alias, None, schedule, command, None)
}

#[cfg(test)]
pub fn add_shell_job(
    config: &Config,
    agent_alias: &str,
    name: Option<String>,
    schedule: Schedule,
    command: &str,
    delivery: Option<DeliveryConfig>,
) -> Result<CronJob> {
    add_shell_job_with_format(
        config,
        agent_alias,
        name,
        schedule,
        command,
        delivery,
        CronShellOutputFormat::default(),
        || Ok(()),
    )
}

pub fn add_shell_job_with_format<G>(
    config: &Config,
    agent_alias: &str,
    name: Option<String>,
    schedule: Schedule,
    command: &str,
    delivery: Option<DeliveryConfig>,
    shell_output_format: CronShellOutputFormat,
    authorize: impl FnOnce() -> Result<G>,
) -> Result<CronJob> {
    let now = Utc::now();
    validate_delivery_config(delivery.as_ref())?;
    validate_schedule(&schedule, now)?;
    let next_run = next_run_for_schedule(&schedule, now)?;
    let id = Uuid::new_v4().to_string();
    let expression = schedule_cron_expression(&schedule).unwrap_or_default();
    let schedule_json = serde_json::to_string(&schedule)?;
    let delivery = delivery.unwrap_or_default();

    let delete_after_run = matches!(schedule, Schedule::At { .. });
    let agent_alias = agent_alias.trim();
    if agent_alias.is_empty() {
        anyhow::bail!("agent_alias is required; cron jobs must name an owning agent");
    }

    let shell_output_format_str = match shell_output_format {
        CronShellOutputFormat::Wrapped => "wrapped",
        CronShellOutputFormat::Raw => "raw",
    };

    with_initialized_connection(config, |conn| {
        let tx = begin_immediate(conn, "shell job insert")?;
        let _authority = authorize()?;
        tx.execute(
            "INSERT INTO cron_jobs (
                id, expression, command, schedule, job_type, prompt, name, session_target, model,
                enabled, delivery, delete_after_run, agent_alias, created_at, next_run, shell_output_format
             ) VALUES (?1, ?2, ?3, ?4, 'shell', NULL, ?5, 'isolated', NULL, 1, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                id,
                expression,
                command,
                schedule_json,
                name,
                serde_json::to_string(&delivery)?,
                if delete_after_run { 1 } else { 0 },
                agent_alias,
                now.to_rfc3339(),
                next_run.to_rfc3339(),
                shell_output_format_str,
            ],
        )
        .context("Failed to insert cron shell job")?;
        tx.commit().context("Failed to commit cron shell job")
    })?;

    get_job(config, &id)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Preserve the existing cron store interface during extraction"
)]
pub fn add_agent_job(
    config: &Config,
    agent_alias: &str,
    name: Option<String>,
    schedule: Schedule,
    prompt: &str,
    session_target: SessionTarget,
    model: Option<String>,
    delivery: Option<DeliveryConfig>,
    delete_after_run: bool,
    allowed_tools: Option<Vec<String>>,
    uses_memory: bool,
) -> Result<CronJob> {
    add_agent_job_bound(
        config,
        agent_alias,
        name,
        schedule,
        prompt,
        session_target,
        model,
        delivery,
        delete_after_run,
        allowed_tools,
        uses_memory,
        None,
    )
}

/// [`add_agent_job`], recording in the same insert the conversation the job
/// was created from. The binding is stored beside the job, never on
/// [`CronJob`], so it is not serialized to tools, the API, or RPC clients.
#[expect(
    clippy::too_many_arguments,
    reason = "the bound variant accepts the job fields and its optional conversation binding"
)]
pub(crate) fn add_agent_job_bound(
    config: &Config,
    agent_alias: &str,
    name: Option<String>,
    schedule: Schedule,
    prompt: &str,
    session_target: SessionTarget,
    model: Option<String>,
    delivery: Option<DeliveryConfig>,
    delete_after_run: bool,
    allowed_tools: Option<Vec<String>>,
    uses_memory: bool,
    conversation_binding: Option<&ConversationBinding>,
) -> Result<CronJob> {
    let now = Utc::now();
    validate_schedule(&schedule, now)?;
    validate_delivery_config(delivery.as_ref())?;
    let next_run = next_run_for_schedule(&schedule, now)?;
    let id = Uuid::new_v4().to_string();
    let expression = schedule_cron_expression(&schedule).unwrap_or_default();
    let schedule_json = serde_json::to_string(&schedule)?;
    let delivery = delivery.unwrap_or_default();
    let agent_alias = agent_alias.trim();
    if agent_alias.is_empty() {
        anyhow::bail!("agent_alias is required; cron jobs must name an owning agent");
    }
    let conversation_binding = conversation_binding
        .map(serde_json::to_string)
        .transpose()?;

    with_initialized_connection(config, |conn| {
        conn.execute(
            "INSERT INTO cron_jobs (
                id, expression, command, schedule, job_type, prompt, name, session_target, model,
                enabled, delivery, delete_after_run, allowed_tools, agent_alias, created_at, next_run,
                uses_memory, conversation_binding
             ) VALUES (?1, ?2, '', ?3, 'agent', ?4, ?5, ?6, ?7, 1, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                       ?15)",
            params![
                id,
                expression,
                schedule_json,
                prompt,
                name,
                session_target.as_str(),
                model,
                serde_json::to_string(&delivery)?,
                if delete_after_run { 1 } else { 0 },
                encode_allowed_tools(allowed_tools.as_ref())?,
                agent_alias,
                now.to_rfc3339(),
                next_run.to_rfc3339(),
                if uses_memory { 1 } else { 0 },
                conversation_binding,
            ],
        )
        .context("Failed to insert cron agent job")?;
        Ok(())
    })?;

    get_job(config, &id)
}

/// The conversation `job_id` was created from, when one was recorded.
///
/// `Ok(None)` covers a job with no binding and a job that no longer exists.
/// A stored value that does not parse is an error: the job is bound, but to
/// nothing this build can resolve, and the caller must not treat that as
/// "never bound".
pub(crate) fn job_conversation_binding(
    config: &Config,
    job_id: &str,
) -> Result<Option<ConversationBinding>> {
    let stored = with_read_connection(config, |conn| {
        conn.query_row(
            "SELECT conversation_binding FROM cron_jobs WHERE id = ?1",
            params![job_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .context("Failed to read cron job conversation binding")
    })?
    .flatten()
    .flatten();
    parse_conversation_binding(stored)
}

fn parse_conversation_binding(stored: Option<String>) -> Result<Option<ConversationBinding>> {
    stored
        .map(|raw| {
            serde_json::from_str(&raw).context("Stored cron job conversation binding is invalid")
        })
        .transpose()
}

/// A job and the conversation binding stored beside it, read by one statement.
/// Whoever decides who may read the job's `last_output` must judge it by this
/// binding: one read later may already have been cleared together with the
/// stored output, while the copy in `job` still holds it.
pub(crate) struct JobSnapshot {
    pub(crate) job: CronJob,
    /// `Err` when a stored binding does not parse: the job is bound, but to
    /// nothing this build can resolve.
    pub(crate) binding: Result<Option<ConversationBinding>>,
}

fn map_job_snapshot_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<JobSnapshot> {
    Ok(JobSnapshot {
        job: map_cron_job_row(row)?,
        binding: parse_conversation_binding(row.get("conversation_binding")?),
    })
}

/// One job owned by `agent_alias`, with its binding. `Ok(None)` when the agent
/// owns no such job.
pub(crate) fn job_snapshot_for_agent(
    config: &Config,
    job_id: &str,
    agent_alias: &str,
) -> Result<Option<JobSnapshot>> {
    let snapshot = with_read_connection(config, |conn| {
        conn.query_row(
            "SELECT id, expression, command, schedule, job_type, prompt, name, session_target, model,
                     enabled, delivery, delete_after_run, created_at, next_run, last_run, last_status, last_output,
                     allowed_tools, source, uses_memory, agent_alias, shell_output_format, conversation_binding
             FROM cron_jobs WHERE id = ?1 AND agent_alias = ?2",
            params![job_id, agent_alias],
            map_job_snapshot_row,
        )
        .optional()
        .context("Failed to read cron job with its conversation binding")
    })?
    .flatten();
    Ok(snapshot.map(|mut snapshot| {
        resolve_declarative_shell_output_format(config, &mut snapshot.job);
        snapshot
    }))
}

pub fn list_jobs(config: &Config) -> Result<Vec<CronJob>> {
    let Some(jobs) = with_read_connection(config, |conn| {
        let mut stmt = conn.prepare(
            "SELECT id, expression, command, schedule, job_type, prompt, name, session_target, model,
                     enabled, delivery, delete_after_run, created_at, next_run, last_run, last_status, last_output,
                     allowed_tools, source, uses_memory, agent_alias, shell_output_format
             FROM cron_jobs ORDER BY next_run ASC",
        )?;

        let rows = stmt.query_map([], map_cron_job_row)?;

        let mut jobs = Vec::new();
        for row in rows {
            let mut job = row?;
            resolve_declarative_shell_output_format(config, &mut job);
            jobs.push(job);
        }
        Ok(jobs)
    })?
    else {
        return Ok(Vec::new());
    };

    Ok(jobs)
}

pub fn get_job(config: &Config, job_id: &str) -> Result<CronJob> {
    let mut job = get_job_raw(config, job_id)?;
    resolve_declarative_shell_output_format(config, &mut job);
    Ok(job)
}

/// The error a lookup for an absent job produces.
///
/// Ownership refusals reuse it, so a job owned by someone else is
/// indistinguishable from one that does not exist. Keeping the wording in one
/// place is what makes that property structural rather than coincidental.
#[must_use]
pub fn job_not_found(job_id: &str) -> anyhow::Error {
    anyhow::Error::msg(format!("Cron job '{job_id}' not found"))
}

/// Read a job only when `agent_alias` is its current owner. The ownership
/// predicate belongs to this SELECT so an operator rename that commits before
/// the read cannot leave the caller with a stale authorization.
///
/// A job owned by someone else reports the same error an absent one reports,
/// so the guard cannot confirm that it exists. Rows predating the
/// `agent_alias` column belong to no agent and are reachable only from the
/// unscoped operator surfaces.
pub fn get_job_for_agent(config: &Config, job_id: &str, agent_alias: &str) -> Result<CronJob> {
    let Some(mut job) = with_read_connection(config, |conn| {
        let mut stmt = conn.prepare(
            "SELECT id, expression, command, schedule, job_type, prompt, name, session_target, model,
                     enabled, delivery, delete_after_run, created_at, next_run, last_run, last_status, last_output,
                     allowed_tools, source, uses_memory, agent_alias, shell_output_format
             FROM cron_jobs WHERE id = ?1 AND agent_alias = ?2",
        )?;

        let mut rows = stmt.query(params![job_id, agent_alias])?;
        if let Some(row) = rows.next()? {
            map_cron_job_row(row).map_err(Into::into)
        } else {
            Err(job_not_found(job_id))
        }
    })?
    else {
        return Err(job_not_found(job_id));
    };

    resolve_declarative_shell_output_format(config, &mut job);
    Ok(job)
}

/// Raw DB row for a job, with no config overlay applied. `shell_output_format`
/// on the returned job is exactly what's stored in the `cron_jobs` column —
/// for a declarative job that is a stale/default value, not the canonical
/// one from `config.cron`. Used by [`update_job`] (through [`get_job_raw_on`])
/// so unrelated patches don't re-persist a config-resolved snapshot into a
/// column declarative jobs don't own; every other caller should use
/// [`get_job`] instead.
fn get_job_raw(config: &Config, job_id: &str) -> Result<CronJob> {
    with_read_connection(config, |conn| get_job_raw_on(conn, job_id))?
        .ok_or_else(|| job_not_found(job_id))
}

fn get_job_raw_on(conn: &Connection, job_id: &str) -> Result<CronJob> {
    get_job_raw_with_token_on(conn, job_id, None)
}

fn get_job_raw_with_token_on(
    conn: &Connection,
    job_id: &str,
    token: Option<&str>,
) -> Result<CronJob> {
    let mut stmt = conn.prepare(
            "SELECT id, expression, command, schedule, job_type, prompt, name, session_target, model,
                     enabled, delivery, delete_after_run, created_at, next_run, last_run, last_status, last_output,
                     allowed_tools, source, uses_memory, agent_alias, shell_output_format
             FROM cron_jobs WHERE id = ?1 AND (?2 IS NULL OR lock_token = ?2)",
        )?;

    let mut rows = stmt.query(params![job_id, token])?;
    if let Some(row) = rows.next()? {
        map_cron_job_row(row).map_err(Into::into)
    } else {
        Err(job_not_found(job_id))
    }
}

pub fn resolve_job_id_or_name(
    config: &Config,
    id_or_name: &str,
    agent_alias: &str,
) -> Result<String> {
    // Fast path: exact ID, scoped the same way the name fallback below is.
    if let Ok(job) = get_job_for_agent(config, id_or_name, agent_alias) {
        return Ok(job.id);
    }

    // Fallback: search by name within the requesting agent's own jobs.
    let jobs = list_jobs_by_agent(config, agent_alias)?;
    let lower = id_or_name.to_lowercase();
    let matches: Vec<&CronJob> = jobs
        .iter()
        .filter(|j| j.name.as_deref().is_some_and(|n| n.to_lowercase() == lower))
        .collect();

    match matches.len() {
        0 => anyhow::bail!("No cron job found with id or name '{id_or_name}'"),
        1 => Ok(matches[0].id.clone()),
        n => anyhow::bail!(
            "Ambiguous name '{id_or_name}': matched {n} jobs — use the job ID instead"
        ),
    }
}

/// Delete a job only if `agent_alias` owns it, in one statement.
///
/// The agent-facing tools authorize with a scoped read and then write. Ownership
/// can change without the job id changing — the operator's agent-rename cascade
/// does exactly that — so a rename landing between the two lets the former owner
/// still delete the job. Matching both columns in the `DELETE` closes that window.
/// A row owned by someone else reports the same not-found error as a missing one,
/// so the guard does not become an existence oracle.
pub fn remove_job_for_agent(config: &Config, id: &str, agent_alias: &str) -> Result<()> {
    let changed = with_initialized_connection(config, |conn| {
        // Owner-guarded job removal deletes the history in the SAME
        // transaction: the run rows no longer cascade, and the ownership
        // guard stays on the job delete — history goes only when the
        // guarded job delete matched.
        let tx = conn.unchecked_transaction()?;
        let changed = tx
            .execute(
                "DELETE FROM cron_jobs WHERE id = ?1 AND agent_alias = ?2",
                params![id, agent_alias],
            )
            .context("Failed to delete cron job")?;
        if changed > 0 {
            tx.execute("DELETE FROM cron_runs WHERE job_id = ?1", params![id])
                .context("Failed to delete cron job run history")?;
        }
        tx.commit().context("Failed to commit cron job removal")?;
        Ok(changed)
    })?;

    if changed == 0 {
        anyhow::bail!("Cron job '{id}' not found");
    }

    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Delete)
            .with_category(::zeroclaw_log::EventCategory::Cron)
            .with_outcome(::zeroclaw_log::EventOutcome::Success)
            .with_attrs(::serde_json::json!({"job_id": id, "agent_alias": agent_alias})),
        "Removed cron job"
    );
    Ok(())
}

pub fn remove_job(config: &Config, id: &str) -> Result<()> {
    let (jobs_deleted, runs_deleted) = with_initialized_connection(config, |conn| {
        let tx = conn.unchecked_transaction()?;
        // Operator-initiated removal deletes the job AND its history —
        // explicitly, now that run rows no longer cascade (they must
        // survive the completion-time auto-delete of one-shots). A job id
        // whose row is already gone but whose retained history remains
        // (a completed auto-delete one-shot, quarantined or owned) is a
        // valid removal target: history-only removal succeeds. When
        // NEITHER exists the transaction is rolled back and nothing is
        // deleted — an unknown id must never destroy data while
        // reporting failure.
        let runs_deleted = tx
            .execute("DELETE FROM cron_runs WHERE job_id = ?1", params![id])
            .context("Failed to delete cron job run history")?;
        let jobs_deleted = tx
            .execute("DELETE FROM cron_jobs WHERE id = ?1", params![id])
            .context("Failed to delete cron job")?;
        if jobs_deleted == 0 && runs_deleted == 0 {
            drop(tx);
            return Ok((0usize, 0usize));
        }
        tx.commit().context("Failed to commit cron job removal")?;
        Ok((jobs_deleted, runs_deleted))
    })?;

    if jobs_deleted == 0 && runs_deleted == 0 {
        anyhow::bail!("Cron job '{id}' not found");
    }

    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Delete)
            .with_category(::zeroclaw_log::EventCategory::Cron)
            .with_outcome(::zeroclaw_log::EventOutcome::Success)
            .with_attrs(::serde_json::json!({
                "job_id": id,
                "runs_deleted": runs_deleted,
                "history_only": jobs_deleted == 0,
            })),
        "Removed cron job"
    );
    Ok(())
}

/// Cron jobs owned by `agent_alias`, for the agent-deletion export-then-delete
/// archive
pub fn list_jobs_by_agent(config: &Config, agent_alias: &str) -> Result<Vec<CronJob>> {
    Ok(list_job_snapshots_by_agent(config, agent_alias)?
        .into_iter()
        .map(|snapshot| snapshot.job)
        .collect())
}

/// [`list_jobs_by_agent`], each job with the binding stored beside it.
pub(crate) fn list_job_snapshots_by_agent(
    config: &Config,
    agent_alias: &str,
) -> Result<Vec<JobSnapshot>> {
    let Some(jobs) = with_read_connection(config, |conn| {
        let mut stmt = conn.prepare(
            "SELECT id, expression, command, schedule, job_type, prompt, name, session_target, model,
                     enabled, delivery, delete_after_run, created_at, next_run, last_run, last_status, last_output,
                     allowed_tools, source, uses_memory, agent_alias, shell_output_format, conversation_binding
             FROM cron_jobs WHERE agent_alias = ?1 ORDER BY next_run ASC",
        )?;
        let rows = stmt.query_map(params![agent_alias], map_job_snapshot_row)?;
        let mut jobs = Vec::new();
        for row in rows {
            let mut snapshot = row?;
            resolve_declarative_shell_output_format(config, &mut snapshot.job);
            jobs.push(snapshot);
        }
        Ok(jobs)
    })?
    else {
        return Ok(Vec::new());
    };
    Ok(jobs)
}

/// Delete every cron job owned by `agent_alias` and its run history,
/// returning the job row count. A job whose owning agent is gone can never
/// run, so the agent deletion removes it.
pub fn remove_jobs_by_agent(config: &Config, agent_alias: &str) -> Result<usize> {
    let changed = with_initialized_connection(config, |conn| {
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM cron_runs WHERE owner_agent = ?1 OR job_id IN
                 (SELECT id FROM cron_jobs WHERE agent_alias = ?1)",
            params![agent_alias],
        )
        .context("Failed to delete run history for agent's cron jobs")?;
        let changed = tx
            .execute(
                "DELETE FROM cron_jobs WHERE agent_alias = ?1",
                params![agent_alias],
            )
            .context("Failed to delete cron jobs for agent")?;
        tx.commit()
            .context("Failed to commit agent cron job removal")?;
        Ok(changed)
    })?;
    Ok(changed)
}

/// Re-point every cron job owned by `from` to `to`, returning the row count.
/// Called by the agent-rename cascade the job keeps running, just
/// under the renamed owner. `agent_alias` is plain TEXT (not a UUID), so this
/// is a direct column update.
pub fn rename_jobs_by_agent(config: &Config, from: &str, to: &str) -> Result<usize> {
    let changed = with_initialized_connection(config, |conn| {
        let tx = conn.unchecked_transaction()?;
        let changed = tx
            .execute(
                "UPDATE cron_jobs SET agent_alias = ?2 WHERE agent_alias = ?1",
                params![from, to],
            )
            .context("Failed to rename cron job owner")?;
        // Run rows follow the rename through their durable CLEANUP owner —
        // including retained rows whose job is already gone — while the
        // historical executing_agent stays the immutable at-time-of-action
        // fact.
        tx.execute(
            "UPDATE cron_runs SET owner_agent = ?2 WHERE owner_agent = ?1",
            params![from, to],
        )
        .context("Failed to re-point run-history cleanup owner")?;
        tx.commit().context("Failed to commit cron owner rename")?;
        Ok(changed)
    })?;
    Ok(changed)
}

/// Re-read the claimed row before execution. The token fences replacement
/// claims, while the projection detects edits between selection and claim.
pub(crate) fn claimed_execution_matches(
    config: &Config,
    selected: &CronJob,
    token: &str,
) -> Result<bool> {
    let Some(matches) = with_read_connection(config, |conn| {
        let mut stmt = conn.prepare(
            "SELECT id, expression, command, schedule, job_type, prompt, name, session_target, model,
                    enabled, delivery, delete_after_run, created_at, next_run, last_run, last_status, last_output,
                    allowed_tools, source, uses_memory, agent_alias, shell_output_format, declaration_digest
             FROM cron_jobs WHERE id = ?1 AND lock_token = ?2",
        )?;
        let mut rows = stmt.query(params![selected.id, token])?;
        let Some(row) = rows.next()? else {
            return Ok(false);
        };
        let current = map_cron_job_row(row)?;
        let digest: Option<String> = row.get(22)?;
        Ok(execution_projection_matches(&current, selected)
            && declaration_digest_matches(config, &current, digest.as_deref())?)
    })?
    else {
        return Ok(false);
    };
    Ok(matches)
}

fn execution_projection_matches(left: &CronJob, right: &CronJob) -> bool {
    left.id == right.id
        && left.source == right.source
        && left.agent_alias == right.agent_alias
        && left.schedule == right.schedule
        && left.command == right.command
        && left.prompt == right.prompt
        && left.name == right.name
        && left.job_type == right.job_type
        && left.session_target == right.session_target
        && left.model == right.model
        && left.enabled == right.enabled
        && left.delivery == right.delivery
        && left.delete_after_run == right.delete_after_run
        && left.allowed_tools == right.allowed_tools
        && left.uses_memory == right.uses_memory
        && left.created_at == right.created_at
        // Declarative output format is resolved from admitted config, not the
        // database shadow column. Imperative format is persisted in the row.
        && (left.source == "declarative" || left.shell_output_format == right.shell_output_format)
}

/// Resolve execution authority from the canonical config. Declarative jobs use
/// the unique enabled config claimant; an imperative job uses its enabled
/// stored owner, falling back to a unique claimant for legacy unowned rows.
pub fn resolve_owning_agent<'a>(config: &'a Config, job: &CronJob) -> Option<&'a str> {
    // Declarative membership belongs to the live config, never to a stored
    // alias from an older reconciliation. A stale or contested owner must not
    // acquire execution authority merely because it remains enabled.
    if job.source == "declarative" {
        return config.agent_for_cron_job(&job.id);
    }
    if !job.agent_alias.is_empty()
        && let Some((alias, agent)) = config.agents.get_key_value(job.agent_alias.as_str())
        && agent.enabled
    {
        return Some(alias.as_str());
    }
    config.agent_for_cron_job(&job.id)
}

/// Log attributes explaining why a job has no owner, so an operator can tell
/// a contested claim (remove one) from a disabled-only claim (enable the
/// agent) from an unclaimed job (add a claim) or a stale stored alias.
pub fn ownership_refusal_attrs(config: &Config, job: &CronJob) -> serde_json::Value {
    let (claim, claimants): (&str, Vec<&str>) = match config.cron_job_claim(&job.id) {
        zeroclaw_config::schema::CronJobClaim::Unclaimed => ("unclaimed", Vec::new()),
        zeroclaw_config::schema::CronJobClaim::DisabledOnly => ("disabled_only", Vec::new()),
        zeroclaw_config::schema::CronJobClaim::Sole(alias) => ("sole", vec![alias]),
        zeroclaw_config::schema::CronJobClaim::Contested(aliases) => ("contested", aliases),
    };
    let stored_alias_disabled = config
        .agents
        .get(job.agent_alias.as_str())
        .is_some_and(|agent| !agent.enabled);
    serde_json::json!({
        "job_id": job.id,
        "stored_alias": job.agent_alias,
        "stored_alias_disabled": stored_alias_disabled,
        "claim": claim,
        "claimants": claimants,
    })
}

pub const NO_OWNER_MESSAGE: &str = "Cron job has no single owning agent; exactly one \
                                           enabled [agents.<x>].cron_jobs list must claim it";

pub fn due_jobs(config: &Config, now: DateTime<Utc>) -> Result<Vec<CronJob>> {
    due_jobs_inner(config, now, false, Some(config.scheduler.max_tasks.max(1)))
}

/// Scheduler selection filters stale declarations and returns all candidates;
/// the poll loop limits starts after admission, not before it.
pub(crate) fn due_jobs_for_execution(config: &Config, now: DateTime<Utc>) -> Result<Vec<CronJob>> {
    due_jobs_inner(config, now, true, None)
}

fn due_jobs_inner(
    config: &Config,
    now: DateTime<Utc>,
    require_matching_config: bool,
    limit: Option<usize>,
) -> Result<Vec<CronJob>> {
    let Some(jobs) = with_read_connection(config, |conn| {
        // Fetch all eligible rows without a SQL LIMIT: ownership and
        // declaration filtering happen before any caller-imposed quota.
        let mut stmt = conn.prepare(
            "SELECT id, expression, command, schedule, job_type, prompt, name, session_target, model,
                     enabled, delivery, delete_after_run, created_at, next_run, last_run, last_status, last_output,
                     allowed_tools, source, uses_memory, agent_alias, shell_output_format, declaration_digest
             FROM cron_jobs
             WHERE enabled = 1 AND next_run <= ?1 AND locked_at IS NULL
             ORDER BY next_run ASC",
        )?;

        let rows = stmt.query_map(params![now.to_rfc3339()], |row| {
            Ok((map_cron_job_row(row)?, row.get::<_, Option<String>>(22)?))
        })?;

        let mut jobs = Vec::new();
        for row in rows {
            match row {
                Ok((mut job, digest)) => {
                    if job.source == "declarative" && !is_valid_declarative_owner(config, &job.id) {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"job_id": job.id})),
                            "Skipping orphaned declarative cron job not present in live config"
                        );
                        continue;
                    }
                    if require_matching_config
                        && !declaration_digest_matches(config, &job, digest.as_deref())?
                    {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Reject
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({"job_id": job.id})),
                            "Skipping cron job whose stored body differs from admitted config"
                        );
                        continue;
                    }
                    // Selected before it is claimed: a job with no single
                    // owner must not be claimed, refused, and released every
                    // poll — that would spin forever at the head of the queue
                    // and hold a max_tasks slot without ever advancing.
                    if resolve_owning_agent(config, &job).is_none() {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(ownership_refusal_attrs(config, &job)),
                            NO_OWNER_MESSAGE
                        );
                        continue;
                    }
                    resolve_declarative_shell_output_format(config, &mut job);
                    jobs.push(job);
                }
                Err(e) => ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "Skipping cron job with unparseable row data"
                ),
            }
        }
        Ok(jobs)
    })?
    else {
        return Ok(Vec::new());
    };

    Ok(match limit {
        Some(limit) => jobs.into_iter().take(limit).collect(),
        None => jobs,
    })
}

/// Every overdue row, including rows with no single owner, because the two
/// startup modes need the unfiltered view for different reasons.
///
/// With `catch_up_on_startup` disabled, startup skips or advances missed
/// occurrences: an unowned one-shot has to be visible here to be retired or
/// advanced, rather than staying overdue until a claim appears and the stale
/// occurrence fires.
///
/// With catch-up enabled, the row is surfaced and then refused by the
/// dispatch guard, which releases its lock; it stays overdue until ownership
/// becomes resolvable. That is the intended behavior for enabled catch-up,
/// and it cannot execute meanwhile: `due_jobs` excludes it from ordinary
/// polling and every execution path refuses an unowned row.
pub fn all_overdue_jobs(config: &Config, now: DateTime<Utc>) -> Result<Vec<CronJob>> {
    all_overdue_jobs_inner(config, now, false)
}

pub(crate) fn overdue_jobs_for_execution(
    config: &Config,
    now: DateTime<Utc>,
) -> Result<Vec<CronJob>> {
    all_overdue_jobs_inner(config, now, true)
}

fn all_overdue_jobs_inner(
    config: &Config,
    now: DateTime<Utc>,
    require_matching_config: bool,
) -> Result<Vec<CronJob>> {
    let Some(jobs) = with_read_connection(config, |conn| {
        let mut stmt = conn.prepare(
            "SELECT id, expression, command, schedule, job_type, prompt, name, session_target, model,
                     enabled, delivery, delete_after_run, created_at, next_run, last_run, last_status, last_output,
                     allowed_tools, source, uses_memory, agent_alias, shell_output_format, declaration_digest
             FROM cron_jobs
             WHERE enabled = 1 AND next_run <= ?1 AND locked_at IS NULL
             ORDER BY next_run ASC",
        )?;

        let rows = stmt.query_map(params![now.to_rfc3339()], |row| {
            Ok((map_cron_job_row(row)?, row.get::<_, Option<String>>(22)?))
        })?;

        let mut jobs = Vec::new();
        for row in rows {
            match row {
                Ok((mut job, digest)) => {
                    if job.source == "declarative" && !is_valid_declarative_owner(config, &job.id) {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"job_id": job.id})),
                            "Skipping orphaned declarative cron job not present in live config"
                        );
                        continue;
                    }
                    if require_matching_config
                        && !declaration_digest_matches(config, &job, digest.as_deref())?
                    {
                        continue;
                    }
                    resolve_declarative_shell_output_format(config, &mut job);
                    jobs.push(job);
                }
                Err(e) => ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "Skipping cron job with unparseable row data"
                ),
            }
        }
        Ok(jobs)
    })?
    else {
        return Ok(Vec::new());
    };

    Ok(jobs)
}

pub fn update_job(config: &Config, job_id: &str, patch: CronJobPatch) -> Result<CronJob> {
    update_job_inner(config, job_id, None, patch)
}

/// Patch a job only if `agent_alias` owns it, with the ownership test carried
/// into the `UPDATE` itself rather than performed as a separate read. See
/// `remove_job_for_agent` for why the separate read is not enough.
pub fn update_job_for_agent(
    config: &Config,
    job_id: &str,
    agent_alias: &str,
    patch: CronJobPatch,
) -> Result<CronJob> {
    // Read-side check first so an ordinary miss gets the usual error before any
    // work happens; the WHERE guard below is what makes the write itself safe.
    get_job_for_agent(config, job_id, agent_alias)?;
    update_job_inner(config, job_id, Some(agent_alias), patch)
}

fn update_job_inner(
    config: &Config,
    job_id: &str,
    owner: Option<&str>,
    patch: CronJobPatch,
) -> Result<CronJob> {
    update_job_authorized(config, job_id, owner, patch, |_| Ok(()))
}

pub fn update_job_authorized<G>(
    config: &Config,
    job_id: &str,
    owner: Option<&str>,
    patch: CronJobPatch,
    authorize: impl FnOnce(&CronJob) -> Result<G>,
) -> Result<CronJob> {
    update_job_authorized_with_owner(config, job_id, owner, patch, None, authorize)
}

/// Operator-only: apply `patch` and make `new_owner` the job's owning agent.
///
/// Ownership is deliberately not a `CronJobPatch` field: that struct is
/// deserialized straight from model-supplied `cron_update` arguments, and an
/// agent must not be able to move its job into another agent's execution
/// context. Only operator entry points (the CLI) reach this function.
///
/// Requesting the job's current owner is a no-op for ownership, so same-owner
/// edits of declarative jobs keep working; an actual transfer of a
/// declarative job is rejected because `[agents.<alias>].cron_jobs` owns it.
pub fn update_job_reassigning_owner(
    config: &Config,
    job_id: &str,
    patch: CronJobPatch,
    new_owner: &str,
) -> Result<CronJob> {
    update_job_authorized_with_owner(config, job_id, None, patch, Some(new_owner), |_| Ok(()))
}

fn update_job_authorized_with_owner<G>(
    config: &Config,
    job_id: &str,
    owner: Option<&str>,
    patch: CronJobPatch,
    new_owner: Option<&str>,
    authorize: impl FnOnce(&CronJob) -> Result<G>,
) -> Result<CronJob> {
    // Start from the raw DB row, not the config-resolved `get_job()` view:
    // for a declarative job, `shell_output_format` isn't DB-owned, so an
    // unrelated patch (e.g. toggling `enabled`) must not re-persist the
    // resolved config value into the column and recreate a second owner.
    with_initialized_connection(config, |connection| {
        let tx = begin_immediate(connection, "job patch")?;
        let conn = &tx;
        let mut job = get_job_raw_on(conn, job_id)?;
        if owner.is_some_and(|owner| owner != job.agent_alias) {
            return Err(job_not_found(job_id));
        }
        // Resolve current authority only after SQLite grants the writer, and hold
        // it through the UPDATE, its commit, and the returned row projection.
        let _authority = authorize(&job)?;
        let explicit_resume = patch.enabled == Some(true);
        let mut schedule_changed = false;
        // Whether this patch changes what a run is told, what it may use, or
        // where its output goes. See the binding rule at the write below.
        let mut redirects_run = false;

        if let Some(schedule) = patch.schedule {
            validate_schedule(&schedule, Utc::now())?;
            job.schedule = schedule;
            job.expression = schedule_cron_expression(&job.schedule).unwrap_or_default();
            schedule_changed = true;
        }
        if let Some(command) = patch.command {
            redirects_run |= job.command != command;
            job.command = command;
        }
        if let Some(prompt) = patch.prompt {
            redirects_run |= job.prompt.as_deref() != Some(prompt.as_str());
            job.prompt = Some(prompt);
        }
        if let Some(name) = patch.name {
            redirects_run |= job.name.as_deref() != Some(name.as_str());
            job.name = Some(name);
        }
        if let Some(enabled) = patch.enabled {
            job.enabled = enabled;
        }
        if let Some(delivery) = patch.delivery {
            // A declarative job's delivery is owned by `[cron.<id>].delivery` in
            // config.toml. Writing it here would appear to succeed and then be
            // silently reverted by `sync_declarative_jobs` on the next daemon
            // start, which rewrites every declarative column from the config.
            // Reject at this boundary rather than persist a value the next sync
            // discards, matching how `shell_output_format` is handled below.
            //
            // Ownership is checked before shape: a declarative job rejects any
            // delivery patch, so reporting a missing recipient first would imply
            // that correcting it would let the write through.
            if job.source == "declarative" {
                anyhow::bail!(
                    "Cron job '{job_id}': delivery is owned by [cron.{job_id}].delivery in \
                     config.toml for a declarative job, not the database. Edit the config \
                     and restart the daemon."
                );
            }
            // Match add_*_job: announce delivery must include channel + to.
            validate_delivery_config(Some(&delivery))?;
            redirects_run |= job.delivery != delivery;
            job.delivery = delivery;
        }
        if let Some(model) = patch.model {
            redirects_run |= job.model.as_deref() != Some(model.as_str());
            job.model = Some(model);
        }
        if let Some(target) = patch.session_target {
            redirects_run |= job.session_target != target;
            job.session_target = target;
        }
        if let Some(delete_after_run) = patch.delete_after_run {
            job.delete_after_run = delete_after_run;
        }
        if let Some(allowed_tools) = patch.allowed_tools {
            // Empty list means "clear the allowlist" (all tools available),
            // not "allow zero tools".
            let allowed_tools = (!allowed_tools.is_empty()).then_some(allowed_tools);
            redirects_run |= job.allowed_tools != allowed_tools;
            job.allowed_tools = allowed_tools;
        }
        if let Some(uses_memory) = patch.uses_memory {
            redirects_run |= job.uses_memory != uses_memory;
            job.uses_memory = uses_memory;
        }
        if let Some(shell_output_format) = patch.shell_output_format {
            // Config-owned (declarative) and non-shell (agent) jobs never store
            // this field: the gateway API already rejects both cases, but this
            // is the core boundary every caller of `update_job` goes through,
            // so it must reject them too rather than silently ignoring or
            // persisting a value execution never consumes.
            if job.source == "declarative" {
                anyhow::bail!(
                    "Cron job '{job_id}': shell_output_format is owned by config.toml for a \
                     declarative job, not the database"
                );
            }
            if job.job_type != JobType::Shell {
                let job_type: &str = job.job_type.into();
                anyhow::bail!(
                    "Cron job '{job_id}': shell_output_format is shell-only and cannot be set on a '{job_type}' job"
                );
            }
            job.shell_output_format = shell_output_format;
        }

        // Only an explicit, different owner is written. The read above and the
        // UPDATE below share one IMMEDIATE transaction, and an unrelated patch
        // binds NULL here so `COALESCE` keeps whatever owner the row has.
        let mut reassigned_owner: Option<String> = None;
        if let Some(requested) = new_owner {
            let requested = requested.trim();
            if requested.is_empty() {
                anyhow::bail!(
                    "{}",
                    zeroclaw_i18n::get_required_cli_string_with_args(
                        "cli-cron-owner-empty",
                        &[("id", job_id)]
                    )
                );
            }
            if requested != job.agent_alias {
                if job.source == "declarative" {
                    anyhow::bail!(
                        "{}",
                        zeroclaw_i18n::get_required_cli_string_with_args(
                            "cli-cron-owner-declarative",
                            &[("id", job_id)]
                        )
                    );
                }
                job.agent_alias = requested.to_string();
                reassigned_owner = Some(job.agent_alias.clone());
                redirects_run = true;
            }
        }

        if schedule_changed {
            job.next_run = next_run_for_schedule(&job.schedule, Utc::now())?;
        }

        // A recorded conversation stays with a job only while the job still does
        // what that conversation set up. A patch that redirects the run drops the
        // record unless it is made from within that same conversation, so one
        // conversation can never repoint a job at another's history. The test is
        // part of the UPDATE itself, and whether the patch redirects the run is
        // judged against the row read in the same transaction, so no other write
        // can land in between: the redirected job never carries the record.
        // The job's `last_output` leaves with the record, since it may repeat
        // the conversation and an unbound job's output is readable by every
        // conversation of the agent.
        let editing_from = patch
            .edited_from
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;

        // Declarative jobs don't own `shell_output_format` — the config is the
        // canonical source, and `resolve_declarative_shell_output_format()` overlays
        // it on every read. Writing the synthesized (Wrapped) value back into the
        // column during an unrelated patch would overwrite whatever was stored
        // there (NULL, garbage, or a future value) with a value the DB doesn't
        // own. Omit the column from the UPDATE for declarative rows so the
        // non-owned shadow stays untouched.
        let changed = if job.source == "declarative" {
            tx.execute(
                "UPDATE cron_jobs
                 SET expression = ?1, command = ?2, schedule = ?3, job_type = ?4, prompt = ?5, name = ?6,
                     session_target = ?7, model = ?8, enabled = ?9, delivery = ?10, delete_after_run = ?11,
                     allowed_tools = ?12, next_run = ?13, uses_memory = ?14,
                     agent_alias = COALESCE(?15, agent_alias),
                     conversation_binding = CASE
                         WHEN ?18 = 0 OR conversation_binding = ?19 THEN conversation_binding
                         ELSE NULL END,
                     last_output = CASE
                         WHEN conversation_binding IS NULL OR ?18 = 0
                             OR conversation_binding = ?19 THEN last_output
                         ELSE NULL END
                 WHERE id = ?16 AND (?17 IS NULL OR agent_alias = ?17)",
                params![
                    job.expression,
                    job.command,
                    serde_json::to_string(&job.schedule)?,
                    <JobType as Into<&str>>::into(job.job_type.clone()).to_string(),
                    job.prompt,
                    job.name,
                    job.session_target.as_str(),
                    job.model,
                    if job.enabled { 1 } else { 0 },
                    serde_json::to_string(&job.delivery)?,
                    if job.delete_after_run { 1 } else { 0 },
                    encode_allowed_tools(job.allowed_tools.as_ref())?,
                    job.next_run.to_rfc3339(),
                    if job.uses_memory { 1 } else { 0 },
                    reassigned_owner,
                    job.id,
                    owner,
                    i32::from(redirects_run),
                    editing_from,
                ],
            )
        } else {
            tx.execute(
                "UPDATE cron_jobs
                 SET expression = ?1, command = ?2, schedule = ?3, job_type = ?4, prompt = ?5, name = ?6,
                     session_target = ?7, model = ?8, enabled = ?9, delivery = ?10, delete_after_run = ?11,
                     allowed_tools = ?12, next_run = ?13, uses_memory = ?14, shell_output_format = ?15,
                     agent_alias = COALESCE(?16, agent_alias),
                     conversation_binding = CASE
                         WHEN ?19 = 0 OR conversation_binding = ?20 THEN conversation_binding
                         ELSE NULL END,
                     last_output = CASE
                         WHEN conversation_binding IS NULL OR ?19 = 0
                             OR conversation_binding = ?20 THEN last_output
                         ELSE NULL END
                 WHERE id = ?17 AND (?18 IS NULL OR agent_alias = ?18)",
                params![
                    job.expression,
                    job.command,
                    serde_json::to_string(&job.schedule)?,
                    <JobType as Into<&str>>::into(job.job_type.clone()).to_string(),
                    job.prompt,
                    job.name,
                    job.session_target.as_str(),
                    job.model,
                    if job.enabled { 1 } else { 0 },
                    serde_json::to_string(&job.delivery)?,
                    if job.delete_after_run { 1 } else { 0 },
                    encode_allowed_tools(job.allowed_tools.as_ref())?,
                    job.next_run.to_rfc3339(),
                    if job.uses_memory { 1 } else { 0 },
                    match job.shell_output_format {
                        CronShellOutputFormat::Wrapped => "wrapped",
                        CronShellOutputFormat::Raw => "raw",
                    },
                    reassigned_owner,
                    job.id,
                    owner,
                    i32::from(redirects_run),
                    editing_from,
                ],
            )
        }
        .context("Failed to update cron job")?;

        // Zero rows means the guard matched nothing: the job moved to another
        // owner after the caller checked ownership.
        if changed == 0 {
            anyhow::bail!("Cron job '{job_id}' not found");
        }
        if explicit_resume {
            conn.execute(
                "UPDATE cron_jobs SET skipped_occurrence_digest = NULL WHERE id = ?1",
                [&job.id],
            )
            .context("Failed to rearm skipped cron occurrence")?;
        }
        tx.commit().context("Failed to commit cron job update")?;
        resolve_declarative_shell_output_format(config, &mut job);
        Ok(job)
    })
}

pub fn record_last_run(
    config: &Config,
    job_id: &str,
    finished_at: DateTime<Utc>,
    success: bool,
    output: &str,
) -> Result<()> {
    let status = if success { "ok" } else { "error" };
    record_last_run_with_status(config, job_id, finished_at, status, output)
}

pub fn record_last_run_with_status(
    config: &Config,
    job_id: &str,
    finished_at: DateTime<Utc>,
    status: &str,
    output: &str,
) -> Result<()> {
    let bounded_output = truncate_cron_output(output);
    with_initialized_connection(config, |conn| {
        apply_last_run_state(conn, job_id, finished_at, status, &bounded_output, false)
    })
}

pub fn reschedule_after_run(
    config: &Config,
    job: &CronJob,
    success: bool,
    output: &str,
) -> Result<()> {
    let status = if success { "ok" } else { "error" };
    reschedule_after_run_with_status(config, job, status, output)
}

pub fn reschedule_after_run_with_status(
    config: &Config,
    job: &CronJob,
    status: &str,
    output: &str,
) -> Result<()> {
    let now = Utc::now();
    let bounded_output = truncate_cron_output(output);

    // One-shot `At` schedules have no future occurrence — record the run
    // result and disable the job so it won't be picked up again.
    if matches!(job.schedule, Schedule::At { .. }) {
        with_initialized_connection(config, |conn| {
            conn.execute(
                "UPDATE cron_jobs
                 SET enabled = 0, last_run = ?1, last_status = ?2, last_output = ?3
                 WHERE id = ?4",
                params![now.to_rfc3339(), status, bounded_output, job.id],
            )
            .context("Failed to disable completed one-shot cron job")?;
            Ok(())
        })
    } else {
        let next_run = next_run_for_schedule(&job.schedule, now)?;
        with_initialized_connection(config, |conn| {
            conn.execute(
                "UPDATE cron_jobs
                 SET next_run = ?1, last_run = ?2, last_status = ?3, last_output = ?4
                 WHERE id = ?5",
                params![
                    next_run.to_rfc3339(),
                    now.to_rfc3339(),
                    status,
                    bounded_output,
                    job.id
                ],
            )
            .context("Failed to update cron job run state")?;
            Ok(())
        })
    }
}

pub fn skip_missed_run(config: &Config, job: &CronJob, now: DateTime<Utc>) -> Result<()> {
    if matches!(job.schedule, Schedule::At { .. }) {
        // One-shot job whose scheduled moment has already passed —
        // disable it so it won't execute late.
        let bounded_output = truncate_cron_output("skipped — catch_up_on_startup disabled");
        with_initialized_connection(config, |conn| {
            conn.execute(
                "UPDATE cron_jobs
                 SET enabled = 0, last_run = ?1, last_status = 'skipped', last_output = ?2
                 WHERE id = ?3",
                params![now.to_rfc3339(), bounded_output, job.id],
            )
            .context("Failed to disable overdue one-shot cron job on startup skip")?;
            Ok(())
        })
    } else {
        // Recurring job — advance next_run to the next future occurrence.
        let next_run = next_run_for_schedule(&job.schedule, now)?;
        with_initialized_connection(config, |conn| {
            conn.execute(
                "UPDATE cron_jobs SET next_run = ?1 WHERE id = ?2",
                params![next_run.to_rfc3339(), job.id],
            )
            .context("Failed to advance next_run on startup skip")?;
            Ok(())
        })
    }
}

pub fn claim_job(config: &Config, job_id: &str, now: DateTime<Utc>) -> Result<bool> {
    with_initialized_connection(config, |conn| {
        let claimed = conn
            .execute(
                "UPDATE cron_jobs SET locked_at = ?1 WHERE id = ?2 AND locked_at IS NULL",
                params![now.to_rfc3339(), job_id],
            )
            .context("Failed to claim cron job for execution")?;
        Ok(claimed == 1)
    })
}

/// Claim a scheduled job with a process-owned execution token.
///
/// Unlike the legacy unqualified claim, this token stays in the live registry
/// until its owner releases it, so concurrent startup recovery cannot reclaim
/// work that is still in flight. Selection and admission remain the caller's
/// responsibility.
pub(crate) fn claim_scheduled_job_with_token(
    config: &Config,
    job_id: &str,
    now: DateTime<Utc>,
) -> Result<Option<String>> {
    let lock_token = new_agent_lock_token();
    register_live_agent_claim(config, job_id, &lock_token);
    let result = with_initialized_connection(config, |conn| {
        let claimed = conn
            .execute(
                "UPDATE cron_jobs SET locked_at = ?1, lock_token = ?2 \
                 WHERE id = ?3 AND locked_at IS NULL",
                params![now.to_rfc3339(), lock_token, job_id],
            )
            .context("Failed to claim scheduled cron job for execution")?;
        Ok((claimed == 1).then(|| lock_token.clone()))
    });
    match result {
        Ok(Some(token)) => Ok(Some(token)),
        Ok(None) => {
            finish_agent_claim(config, job_id, &lock_token);
            Ok(None)
        }
        Err(error) => {
            // Opening the DB or executing its UPDATE failed; its commit state
            // may be ambiguous. Leave the token live until process restart so
            // same-process recovery cannot release a possibly acquired claim.
            Err(error)
        }
    }
}

/// Claim a job only while it is still owned by `agent_alias`.
///
/// The owner predicate is part of the atomic claim update. This is the
/// linearization point for an agent-facing manual trigger: a rename that wins
/// before this statement prevents the former owner from executing the job.
pub fn claim_job_for_agent(
    config: &Config,
    job_id: &str,
    agent_alias: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    let token = claim_job_for_agent_with_token(config, job_id, agent_alias, now)?;
    if let Some(token) = token.as_deref() {
        // This compatibility wrapper cannot own a guard, so it must not leave
        // a token marked live beyond the claim operation itself.
        finish_agent_claim(config, job_id, token);
    }
    Ok(token.is_some())
}

/// Claim an agent-owned job and return the opaque claim token.
///
/// The token identifies this specific execution. It lets cleanup release only
/// the claim it acquired, so a cancelled run cannot clear a later execution's
/// lock for the same job.
pub fn claim_job_for_agent_with_token(
    config: &Config,
    job_id: &str,
    agent_alias: &str,
    now: DateTime<Utc>,
) -> Result<Option<String>> {
    let lock_token = new_agent_lock_token();
    register_live_agent_claim(config, job_id, &lock_token);
    let result = with_initialized_connection(config, |conn| {
        let claimed = conn
            .execute(
                "UPDATE cron_jobs
                 SET locked_at = ?1, lock_token = ?2
                 WHERE id = ?3 AND agent_alias = ?4 AND locked_at IS NULL",
                params![now.to_rfc3339(), lock_token, job_id, agent_alias],
            )
            .context("Failed to claim agent-owned cron job for execution")?;
        Ok(if claimed == 1 {
            Some(lock_token.clone())
        } else {
            None
        })
    });
    match result {
        Ok(Some(token)) => Ok(Some(token)),
        Ok(None) => {
            finish_agent_claim(config, job_id, &lock_token);
            Ok(None)
        }
        Err(error) => {
            // As with scheduled claims, a failed SQLite operation may have
            // an ambiguous commit outcome. Keep the token live until restart.
            Err(error)
        }
    }
}

/// Release an agent claim only when it still owns the supplied token.
pub fn release_job_for_token(config: &Config, job_id: &str, lock_token: &str) -> Result<bool> {
    #[cfg(any(test, feature = "test-util"))]
    if should_force_release_failure(config) {
        anyhow::bail!("forced cron lock release failure for test");
    }

    let changed = with_initialized_connection(config, |conn| {
        conn.execute(
            "UPDATE cron_jobs
             SET locked_at = NULL, lock_token = NULL
             WHERE id = ?1 AND lock_token = ?2",
            params![job_id, lock_token],
        )
        .context("Failed to release cron job lock")
    })?;
    if changed == 1 {
        finish_agent_claim(config, job_id, lock_token);
    }
    Ok(changed == 1)
}

pub fn release_job(config: &Config, job_id: &str) -> Result<()> {
    with_initialized_connection(config, |conn| {
        conn.execute(
            "UPDATE cron_jobs SET locked_at = NULL, lock_token = NULL WHERE id = ?1",
            params![job_id],
        )
        .context("Failed to release cron job lock")?;
        Ok(())
    })
}

fn clear_stale_locks_inner(config: &Config, before_update: impl FnOnce()) -> Result<usize> {
    // Keep the registry lock through the snapshot and the cleanup UPDATE. A
    // new manual claim registers its token before writing the row; holding the
    // same lock here makes that admission wait until recovery has finished, so
    // recovery cannot clear a claim that was admitted during its stale-token
    // snapshot.
    let claims = LIVE_AGENT_CLAIM_TOKENS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let db_path = cron_db_path(config);
    let live_tokens = claims
        .iter()
        .filter_map(|(path, _, token)| (path == &db_path).then_some(token.clone()))
        .collect::<HashSet<_>>();

    before_update();

    let cleared = with_read_connection(config, |conn| {
        let changed = if live_tokens.is_empty() {
            conn.execute(
                "UPDATE cron_jobs
                 SET locked_at = NULL, lock_token = NULL
                 WHERE locked_at IS NOT NULL",
                [],
            )?
        } else {
            let placeholders = std::iter::repeat_n("?", live_tokens.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "UPDATE cron_jobs
                 SET locked_at = NULL, lock_token = NULL
                 WHERE locked_at IS NOT NULL
                   AND (lock_token IS NULL OR lock_token NOT IN ({placeholders}))"
            );
            conn.execute(&sql, rusqlite::params_from_iter(live_tokens.iter()))?
        };
        Ok(changed)
    })?;
    Ok(cleared.unwrap_or(0))
}

pub fn clear_stale_locks(config: &Config) -> Result<usize> {
    clear_stale_locks_inner(config, || {})
}

/// The three independent outcomes recorded per run beside the derived
/// `status` rollup: did the turn itself complete (`ok | error`), what
/// happened to the configured delivery attempt
/// (`not_required | delivered | failed | skipped`), and did the
/// run land in the conversation it is bound to
/// (`not_bound | persisted | skipped | failed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunOutcomes<'a> {
    pub execution: &'a str,
    pub delivery: &'a str,
    pub persistence: &'a str,
}

/// The immutable provenance stamped on a run record, side by side, as
/// at-time-of-action facts: the initiating principal (serialized verbatim)
/// and the executing agent's canonical alias. Later job renames or owner
/// changes never rewrite what a historical row reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunProvenance<'a> {
    pub principal: Option<&'a zeroclaw_api::ingress::InternalPrincipal>,
    pub executing_agent: Option<&'a str>,
    /// The job's `source` (`imperative` / `declarative`) at time of action,
    /// so a run row retained past its job's deletion stays reachable by the
    /// declarative cleanup that owns that id space.
    pub job_source: Option<&'a str>,
}

pub fn record_run(
    config: &Config,
    job_id: &str,
    started_at: DateTime<Utc>,
    finished_at: DateTime<Utc>,
    status: &str,
    outcomes: RunOutcomes<'_>,
    provenance: RunProvenance<'_>,
    output: Option<&str>,
    duration_ms: i64,
) -> Result<()> {
    let bounded_output = output.map(truncate_cron_output);
    with_initialized_connection(config, |conn| {
        // Wrap INSERT + pruning DELETE in an explicit transaction so that
        // if the DELETE fails, the INSERT is rolled back and the run table
        // cannot grow unboundedly.
        let tx = conn.unchecked_transaction()?;

        insert_run_and_prune(
            &tx,
            config,
            job_id,
            started_at,
            finished_at,
            status,
            outcomes,
            provenance,
            bounded_output.as_deref(),
            duration_ms,
        )?;

        tx.commit()
            .context("Failed to commit cron run transaction")?;
        Ok(())
    })
}

/// Check the live job inside the same transaction as the completion write.
/// Removal wins over a late completion, so deleted history cannot reappear.
/// A transferred declarative row may keep the run in its original owner's
/// history, but must not receive the old run's summary or schedule changes.
fn job_accepts_completion(conn: &Connection, job: &CronJob) -> Result<bool> {
    let (source, owner): (Option<String>, Option<String>) = match conn.query_row(
        "SELECT source, agent_alias FROM cron_jobs WHERE id = ?1",
        [&job.id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ) {
        Ok(values) => values,
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            anyhow::bail!(
                "cron job '{}' was removed while its run was executing",
                job.id
            );
        }
        Err(error) => return Err(error.into()),
    };
    let source = source.as_deref().unwrap_or("imperative");
    Ok((source != "declarative" && job.source != "declarative")
        || (source == job.source && owner.as_deref().unwrap_or("").trim() == job.agent_alias))
}

pub fn persist_manual_run_result(
    config: &Config,
    job: &CronJob,
    started_at: DateTime<Utc>,
    finished_at: DateTime<Utc>,
    status: &str,
    outcomes: RunOutcomes<'_>,
    provenance: RunProvenance<'_>,
    output: Option<&str>,
    duration_ms: i64,
) -> Result<()> {
    let bounded_output = output.map(truncate_cron_output);

    with_initialized_connection(config, |conn| {
        let tx = conn.unchecked_transaction()?;

        let update_job = job_accepts_completion(&tx, job)?;

        insert_run_and_prune(
            &tx,
            config,
            &job.id,
            started_at,
            finished_at,
            status,
            outcomes,
            provenance,
            bounded_output.as_deref(),
            duration_ms,
        )?;

        if update_job {
            apply_last_run_state(
                &tx,
                &job.id,
                finished_at,
                status,
                bounded_output.as_deref().unwrap_or(""),
                persistence_ties_output(outcomes.persistence),
            )?;
        }

        tx.commit()
            .context("Failed to commit manual cron run result transaction")?;
        Ok(())
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "Preserve the existing cron store interface during extraction"
)]
pub fn persist_run_result(
    config: &Config,
    job: &CronJob,
    started_at: DateTime<Utc>,
    finished_at: DateTime<Utc>,
    job_state_at: DateTime<Utc>,
    status: &str,
    outcomes: RunOutcomes<'_>,
    provenance: RunProvenance<'_>,
    output: Option<&str>,
    duration_ms: i64,
    action: RunCompletionAction,
) -> Result<()> {
    let bounded_output = output.map(truncate_cron_output);

    with_initialized_connection(config, |conn| {
        let tx = conn.unchecked_transaction()?;

        let update_job = job_accepts_completion(&tx, job)?;

        insert_run_and_prune(
            &tx,
            config,
            &job.id,
            started_at,
            finished_at,
            status,
            outcomes,
            provenance,
            bounded_output.as_deref(),
            duration_ms,
        )?;

        if update_job {
            apply_run_completion_state(
                &tx,
                config,
                job,
                job_state_at,
                status,
                bounded_output.as_deref(),
                persistence_ties_output(outcomes.persistence),
                action,
            )?;
        }

        tx.commit()
            .context("Failed to commit cron run result transaction")?;
        Ok(())
    })
}

pub fn persist_run_completion_state(
    config: &Config,
    job: &CronJob,
    job_state_at: DateTime<Utc>,
    status: &str,
    output: Option<&str>,
    ties_output: bool,
    action: RunCompletionAction,
) -> Result<()> {
    with_initialized_connection(config, |conn| {
        let tx = conn.unchecked_transaction()?;
        if job_accepts_completion(&tx, job)? {
            apply_run_completion_state(
                &tx,
                config,
                job,
                job_state_at,
                status,
                output,
                ties_output,
                action,
            )?;
        }
        tx.commit()
            .context("Failed to commit cron completion state")
    })
}

fn insert_run_and_prune(
    conn: &Connection,
    config: &Config,
    job_id: &str,
    started_at: DateTime<Utc>,
    finished_at: DateTime<Utc>,
    status: &str,
    outcomes: RunOutcomes<'_>,
    provenance: RunProvenance<'_>,
    output: Option<&str>,
    duration_ms: i64,
) -> Result<()> {
    let principal_json = provenance
        .principal
        .map(serde_json::to_string)
        .transpose()
        .context("Failed to serialize run principal")?;
    conn.execute(
        "INSERT INTO cron_runs (job_id, started_at, finished_at, status, output, duration_ms,
                                execution, delivery, persistence, principal, executing_agent,
                                job_source, owner_agent)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            job_id,
            started_at.to_rfc3339(),
            finished_at.to_rfc3339(),
            status,
            output,
            duration_ms,
            outcomes.execution,
            outcomes.delivery,
            outcomes.persistence,
            principal_json,
            provenance.executing_agent,
            provenance.job_source,
            // The cleanup owner STARTS as the executing agent and then
            // follows renames; the executing_agent column above never does.
            provenance.executing_agent,
        ],
    )
    .context("Failed to insert cron run")?;

    let keep = i64::from(config.scheduler.max_run_history.max(1));
    conn.execute(
        "DELETE FROM cron_runs
         WHERE job_id = ?1
           AND id NOT IN (
             SELECT id FROM cron_runs
             WHERE job_id = ?1
             ORDER BY started_at DESC, id DESC
             LIMIT ?2
           )",
        params![job_id, keep],
    )
    .context("Failed to prune cron run history")?;

    Ok(())
}

/// The `last_output` a finished run leaves on its job. A run tied to a
/// conversation leaves none on a job that no longer has that binding: an
/// edit that removed the binding while the run was executing must not be
/// followed by output drawn from the conversation, readable by everyone.
const LAST_OUTPUT_AFTER_RUN: &str =
    "CASE WHEN :ties_output AND conversation_binding IS NULL THEN NULL ELSE :output END";

fn apply_last_run_state(
    conn: &Connection,
    job_id: &str,
    finished_at: DateTime<Utc>,
    status: &str,
    output: &str,
    ties_output: bool,
) -> Result<()> {
    conn.execute(
        &format!(
            "UPDATE cron_jobs
             SET last_run = :last_run, last_status = :status,
                 last_output = {LAST_OUTPUT_AFTER_RUN}
             WHERE id = :id"
        ),
        rusqlite::named_params! {
            ":last_run": finished_at.to_rfc3339(),
            ":status": status,
            ":ties_output": ties_output,
            ":output": output,
            ":id": job_id,
        },
    )
    .context("Failed to update cron last run fields")?;
    Ok(())
}

fn truncate_cron_output(output: &str) -> String {
    if output.len() <= MAX_CRON_OUTPUT_BYTES {
        return output.to_string();
    }

    if MAX_CRON_OUTPUT_BYTES <= TRUNCATED_OUTPUT_MARKER.len() {
        return TRUNCATED_OUTPUT_MARKER.to_string();
    }

    let mut cutoff = MAX_CRON_OUTPUT_BYTES - TRUNCATED_OUTPUT_MARKER.len();
    while cutoff > 0 && !output.is_char_boundary(cutoff) {
        cutoff -= 1;
    }

    let mut truncated = output.get(..cutoff).unwrap_or_default().to_string();
    truncated.push_str(TRUNCATED_OUTPUT_MARKER);
    truncated
}

const RUN_SELECT_COLUMNS: &str = "id, job_id, started_at, finished_at, status, output, duration_ms,
                    execution, delivery, persistence, principal, executing_agent, job_source,
                    owner_agent";

fn map_run_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CronRun> {
    Ok(CronRun {
        id: row.get(0)?,
        job_id: row.get(1)?,
        started_at: parse_rfc3339(&row.get::<_, String>(2)?).map_err(sql_conversion_error)?,
        finished_at: parse_rfc3339(&row.get::<_, String>(3)?).map_err(sql_conversion_error)?,
        status: row.get(4)?,
        output: row.get(5)?,
        duration_ms: row.get(6)?,
        execution: row.get(7)?,
        delivery: row.get(8)?,
        persistence: row.get(9)?,
        principal: row
            .get::<_, Option<String>>(10)?
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok()),
        executing_agent: row.get(11)?,
        job_source: row.get(12)?,
        owner_agent: row.get(13)?,
    })
}

pub fn list_runs(config: &Config, job_id: &str, limit: usize) -> Result<Vec<CronRun>> {
    let Some(runs) = with_read_connection(config, |conn| {
        let lim = i64::try_from(limit.max(1)).context("Run history limit overflow")?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {RUN_SELECT_COLUMNS}
             FROM cron_runs
             WHERE job_id = ?1
             ORDER BY started_at DESC, id DESC
             LIMIT ?2"
        ))?;

        let rows = stmt.query_map(params![job_id, lim], map_run_row)?;

        let mut runs = Vec::new();
        for row in rows {
            runs.push(row?);
        }
        Ok(runs)
    })?
    else {
        return Ok(Vec::new());
    };

    Ok(runs)
}

/// List the most recent runs across all jobs, newest first. Operator-scope
/// read used by `zeroclaw cron runs` without a `--job` filter.
pub fn list_recent_runs(config: &Config, limit: usize) -> Result<Vec<CronRun>> {
    let Some(runs) = with_read_connection(config, |conn| {
        let lim = i64::try_from(limit.max(1)).context("Run history limit overflow")?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {RUN_SELECT_COLUMNS}
             FROM cron_runs
             ORDER BY started_at DESC, id DESC
             LIMIT ?1"
        ))?;

        let rows = stmt.query_map(params![lim], map_run_row)?;

        let mut runs = Vec::new();
        for row in rows {
            runs.push(row?);
        }
        Ok(runs)
    })?
    else {
        return Ok(Vec::new());
    };

    Ok(runs)
}

/// Owner-scoped run-history read: the ownership predicate rides the SAME
/// query that returns the rows, so authorization and retrieval can never
/// straddle a concurrent rename or owner re-point — the row set is decided
/// atomically by one statement. A row belongs to the caller when its
/// durable cleanup owner matches; a legacy row recorded before ownership
/// existed belongs to whoever currently owns the live job.
pub fn list_runs_for_agent(
    config: &Config,
    job_id: &str,
    agent_alias: &str,
    limit: usize,
) -> Result<Vec<CronRun>> {
    let Some(runs) = with_read_connection(config, |conn| {
        let lim = i64::try_from(limit.max(1)).context("Run history limit overflow")?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {RUN_SELECT_COLUMNS}
             FROM cron_runs
             WHERE job_id = ?1
               AND (owner_agent = ?2
                    OR (owner_agent IS NULL
                        AND EXISTS (SELECT 1 FROM cron_jobs
                                    WHERE id = ?1 AND agent_alias = ?2)))
             ORDER BY started_at DESC, id DESC
             LIMIT ?3"
        ))?;

        let rows = stmt.query_map(params![job_id, agent_alias, lim], map_run_row)?;

        let mut runs = Vec::new();
        for row in rows {
            runs.push(row?);
        }
        Ok(runs)
    })?
    else {
        return Ok(Vec::new());
    };

    Ok(runs)
}

fn parse_rfc3339(raw: &str) -> Result<DateTime<Utc>> {
    let parsed = DateTime::parse_from_rfc3339(raw)
        .with_context(|| format!("Invalid RFC3339 timestamp in cron DB: {raw}"))?;
    Ok(parsed.with_timezone(&Utc))
}

fn sql_conversion_error(err: anyhow::Error) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(err.into())
}

fn map_cron_job_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CronJob> {
    let expression: String = row.get(1)?;
    let schedule_raw: Option<String> = row.get(3)?;
    let schedule =
        decode_schedule(schedule_raw.as_deref(), &expression).map_err(sql_conversion_error)?;

    let delivery_raw: Option<String> = row.get(10)?;
    let delivery = decode_delivery(delivery_raw.as_deref()).map_err(sql_conversion_error)?;

    let next_run_raw: String = row.get(13)?;
    let last_run_raw: Option<String> = row.get(14)?;
    let created_at_raw: String = row.get(12)?;
    let allowed_tools_raw: Option<String> = row.get(17)?;
    let source: Option<String> = row.get(18)?;
    let uses_memory: Option<i64> = row.get(19)?;
    let agent_alias: Option<String> = row.get(20)?;
    // Declarative jobs never own this column — sync_declarative_jobs skips it
    // and resolve_declarative_shell_output_format() overwrites from config.
    // Skip reading column 21 entirely for declarative rows: the source
    // ownership is already determined, and attempting a typed String read
    // on a non-owned BLOB shadow would fail before the ownership branch
    // can take effect.
    let shell_output_format = if source.as_deref() == Some("declarative") {
        CronShellOutputFormat::default()
    } else {
        let raw: Option<String> = row.get(21)?;
        decode_shell_output_format(raw.as_deref()).map_err(sql_conversion_error)?
    };

    Ok(CronJob {
        id: row.get(0)?,
        expression,
        schedule,
        command: row.get(2)?,
        job_type: row.get(4)?,
        prompt: row.get(5)?,
        name: row.get(6)?,
        session_target: SessionTarget::parse(&row.get::<_, String>(7)?),
        model: row.get(8)?,
        agent_alias: agent_alias
            .map(|s| s.trim().to_string())
            .unwrap_or_default(),
        enabled: row.get::<_, i64>(9)? != 0,
        delivery,
        delete_after_run: row.get::<_, i64>(11)? != 0,
        source: source.unwrap_or_else(|| "imperative".to_string()),
        uses_memory: uses_memory != Some(0),
        shell_output_format,
        created_at: parse_rfc3339(&created_at_raw).map_err(sql_conversion_error)?,
        next_run: parse_rfc3339(&next_run_raw).map_err(sql_conversion_error)?,
        last_run: match last_run_raw {
            Some(raw) => Some(parse_rfc3339(&raw).map_err(sql_conversion_error)?),
            None => None,
        },
        last_status: row.get(15)?,
        last_output: row.get(16)?,
        allowed_tools: decode_allowed_tools(allowed_tools_raw.as_deref())
            .map_err(sql_conversion_error)?,
    })
}

/// For declarative jobs, resolve `shell_output_format` from the canonical
/// config source instead of the DB column (which stays at the default).
fn resolve_declarative_shell_output_format(config: &Config, job: &mut CronJob) {
    if job.source == "declarative"
        && let Some(decl) = config.cron.get(&job.id)
    {
        job.shell_output_format = decl.shell_output_format.clone();
    }
}

/// Returns `true` if a declarative job still has a live config owner.
/// Covers both `config.cron` entries and derived declarations like
/// `__builtin_backup` (from `config.backup.schedule_cron`).
pub fn is_valid_declarative_owner(config: &Config, job_id: &str) -> bool {
    if config.cron.contains_key(job_id) {
        return true;
    }
    // __builtin_backup is derived from config.backup.schedule_cron and
    // synced as source = 'declarative' by the scheduler startup path.
    if job_id == "__builtin_backup" && config.backup.schedule_cron.is_some() {
        return true;
    }
    false
}

/// Materialize the scheduler's declarations from the admitted config. The
/// built-in backup is derived here so reconciliation and admission agree.
pub(crate) fn builtin_backup_declaration(
    config: &Config,
) -> Option<zeroclaw_config::schema::CronJobDecl> {
    config
        .backup
        .schedule_cron
        .as_ref()
        .map(|expression| zeroclaw_config::schema::CronJobDecl {
            name: Some("Scheduled backup".into()),
            schedule: zeroclaw_config::schema::CronScheduleDecl::Cron {
                expr: expression.clone(),
                tz: config.backup.schedule_timezone.clone(),
            },
            command: Some("backup create".into()),
            ..Default::default()
        })
}

pub(crate) fn effective_declarative_jobs(
    config: &Config,
) -> std::collections::HashMap<String, zeroclaw_config::schema::CronJobDecl> {
    let mut declarations = config.cron.clone();
    if let Some(backup) = builtin_backup_declaration(config) {
        declarations.insert("__builtin_backup".into(), backup);
    }
    declarations
}

/// Stable, versioned receipt of exactly the declaration materialized in the
/// cron row. It is an execution fence, not config or policy authority. New
/// declaration fields automatically participate in the serialized digest.
fn declaration_digest(
    declaration: &zeroclaw_config::schema::CronJobDecl,
    effective_owner: &str,
) -> Result<String> {
    let encoded = serde_json::to_vec(&(effective_owner, declaration))
        .context("Failed to encode cron declaration")?;
    let mut hash = Sha256::new();
    hash.update(b"zeroclaw-cron-declaration-v1\0");
    hash.update(encoded);
    Ok(format!("v1:{:x}", hash.finalize()))
}

fn config_declaration_digest_for_job(config: &Config, job: &CronJob) -> Result<Option<String>> {
    let backup = (job.id == "__builtin_backup")
        .then(|| builtin_backup_declaration(config))
        .flatten();
    let Some(declaration) = backup.as_ref().or_else(|| config.cron.get(&job.id)) else {
        return Ok(None);
    };
    let Some(owner) = config.agent_for_cron_job(&job.id) else {
        return Ok(None);
    };
    declaration_digest(declaration, owner).map(Some)
}

fn declaration_digest_matches(
    config: &Config,
    job: &CronJob,
    digest: Option<&str>,
) -> Result<bool> {
    if !declarative_job_matches_config(config, job) {
        return Ok(false);
    }
    if job.source != "declarative" {
        return Ok(true);
    }
    let expected = config_declaration_digest_for_job(config, job)?;
    Ok(expected.is_some() && digest == expected.as_deref())
}

/// Compare the execution-bearing projection of a selected job against its
/// admitted configuration. No reconciliation flag or cached policy is kept:
/// the selected row and the request's config snapshot remain authoritative.
pub(crate) fn declarative_job_matches_config(config: &Config, job: &CronJob) -> bool {
    if job.source != "declarative" {
        // A stale imperative row must not run under a newly introduced
        // same-ID declaration before reconciliation changes its source.
        return !config.cron.contains_key(&job.id)
            && !(job.id == "__builtin_backup" && config.backup.schedule_cron.is_some());
    }
    let backup = (job.id == "__builtin_backup")
        .then(|| builtin_backup_declaration(config))
        .flatten();
    let declaration = match backup.as_ref().or_else(|| config.cron.get(&job.id)) {
        Some(declaration) => declaration,
        None => return false,
    };
    if validate_decl(&job.id, declaration).is_err()
        || validate_delivery_config(
            declaration
                .delivery
                .as_ref()
                .map(convert_delivery_decl)
                .as_ref(),
        )
        .is_err()
    {
        return false;
    }
    let Ok(schedule) = convert_schedule_decl(&declaration.schedule) else {
        return false;
    };
    let Ok(job_type) = JobType::try_from(declaration.job_type.as_str()) else {
        return false;
    };
    let session_target = match declaration.session_target.as_deref() {
        Some(value) => match SessionTarget::try_parse(value) {
            Ok(value) => value,
            Err(_) => return false,
        },
        None => SessionTarget::Isolated,
    };
    let delivery = declaration
        .delivery
        .as_ref()
        .map(convert_delivery_decl)
        .unwrap_or_default();
    job.schedule == schedule
        && job.job_type == job_type
        && job.command == declaration.command.as_deref().unwrap_or("")
        && job.prompt == declaration.prompt
        // Explicitly disabled declarations cannot authorize execution. A
        // row disabled by a completed one-shot or an operator pause remains
        // manually runnable, so do not compare the mutable row enabled bit.
        && declaration.enabled
        && job.model == declaration.model
        && job.session_target == session_target
        && job.allowed_tools == declaration.allowed_tools
        && job.uses_memory == declaration.uses_memory
        && job.delivery == delivery
        && job.delete_after_run == matches!(schedule, Schedule::At { .. })
}

fn decode_schedule(schedule_raw: Option<&str>, expression: &str) -> Result<Schedule> {
    if let Some(raw) = schedule_raw {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return serde_json::from_str(trimmed)
                .with_context(|| format!("Failed to parse cron schedule JSON: {trimmed}"));
        }
    }

    if expression.trim().is_empty() {
        anyhow::bail!("Missing schedule and legacy expression for cron job")
    }

    Ok(Schedule::Cron {
        expr: expression.to_string(),
        tz: None,
    })
}

fn decode_delivery(delivery_raw: Option<&str>) -> Result<DeliveryConfig> {
    if let Some(raw) = delivery_raw {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return serde_json::from_str(trimmed)
                .with_context(|| format!("Failed to parse cron delivery JSON: {trimmed}"));
        }
    }
    Ok(DeliveryConfig::default())
}

fn encode_allowed_tools(allowed_tools: Option<&Vec<String>>) -> Result<Option<String>> {
    allowed_tools
        .map(serde_json::to_string)
        .transpose()
        .context("Failed to serialize cron allowed_tools")
}

fn decode_shell_output_format(raw: Option<&str>) -> Result<CronShellOutputFormat> {
    // Exact match against the canonical `#[serde(rename_all = "snake_case")]`
    // spellings, not a JSON-string round trip: wrapping arbitrary stored text
    // in quotes and handing it to a JSON parser would let an escape sequence
    // in the raw column (e.g. `raw`) decode as a different value than
    // what was actually persisted.
    match raw {
        None => {
            anyhow::bail!("cron shell_output_format column is NULL; schema requires TEXT NOT NULL")
        }
        Some("wrapped") => Ok(CronShellOutputFormat::Wrapped),
        Some("raw") => Ok(CronShellOutputFormat::Raw),
        Some(other) => anyhow::bail!("Unknown cron shell_output_format value: {other:?}"),
    }
}

fn decode_allowed_tools(raw: Option<&str>) -> Result<Option<Vec<String>>> {
    if let Some(raw) = raw {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return serde_json::from_str(trimmed)
                .map(Some)
                .with_context(|| format!("Failed to parse cron allowed_tools JSON: {trimmed}"));
        }
    }
    Ok(None)
}

pub fn sync_declarative_jobs(
    config: &Config,
    decls: &std::collections::HashMap<String, zeroclaw_config::schema::CronJobDecl>,
) -> Result<()> {
    use zeroclaw_config::schema::CronScheduleDecl;

    if decls.is_empty() {
        // If no declarative jobs are defined, clean up previously synced
        // declarative jobs only when cron storage already exists. A fresh
        // workspace with nothing to sync should stay DB-free on daemon start.
        let _ = with_existing_initialized_connection(config, |conn| {
            // Job and history go together or not at all: with the run-row
            // foreign key gone, only a transaction keeps removal atomic.
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "DELETE FROM cron_runs WHERE job_source = 'declarative' OR job_id IN
                     (SELECT id FROM cron_jobs WHERE source = 'declarative')",
                [],
            )
            .context("Failed to remove stale declarative cron run history")?;
            let deleted = tx
                .execute("DELETE FROM cron_jobs WHERE source = 'declarative'", [])
                .context("Failed to remove stale declarative cron jobs")?;
            tx.commit()
                .context("Failed to commit stale declarative cron removal")?;
            if deleted > 0 {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(::serde_json::json!({"count": deleted})),
                    "Removed declarative cron jobs no longer in config"
                );
            }
            Ok(())
        })?;
        return Ok(());
    }

    // Validate declarations before touching the DB.
    for (id, decl) in decls {
        validate_decl(id, decl)?;
    }

    let now = Utc::now();

    with_initialized_connection(config, |conn| {
        // All declarations and removals commit together. If a later schedule
        // or SQLite write fails, no earlier declaration becomes visible.
        let tx = begin_immediate(conn, "declarative reconciliation")?;
        let mut removed_ids = Vec::new();
        let mut inserted_ids = Vec::new();
        let mut updated_ids = Vec::new();
        // Collect IDs of all declarative jobs currently defined in config.
        let config_ids: std::collections::HashSet<&str> =
            decls.keys().map(String::as_str).collect();

        // Remove declarative jobs no longer in config.
        {
            let mut stmt = tx.prepare("SELECT id FROM cron_jobs WHERE source = 'declarative'")?;
            let db_ids: Vec<String> = stmt
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            for db_id in &db_ids {
                if !config_ids.contains(db_id.as_str()) {
                    // Job and history go together or not at all: with the
                    // run-row foreign key gone, only a transaction keeps
                    // removal atomic.
                    tx.execute("DELETE FROM cron_runs WHERE job_id = ?1", params![db_id])
                        .with_context(|| {
                            format!(
                                "Failed to remove run history of stale declarative cron job '{db_id}'"
                            )
                        })?;
                    tx.execute("DELETE FROM cron_jobs WHERE id = ?1", params![db_id])
                        .with_context(|| {
                            format!("Failed to remove stale declarative cron job '{db_id}'")
                        })?;
                    removed_ids.push(db_id.clone());
                }
            }

            // Retained run rows whose declarative job is already gone (a
            // completed auto-delete one-shot) are reachable only through
            // their own `job_source` stamp: purge the ones whose id has
            // left the config, exactly as the live-job pass above does.
            let mut stmt = tx.prepare(
                "SELECT DISTINCT job_id FROM cron_runs WHERE job_source = 'declarative'",
            )?;
            let run_ids: Vec<String> = stmt
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            for run_id in &run_ids {
                if !config_ids.contains(run_id.as_str()) {
                    tx.execute("DELETE FROM cron_runs WHERE job_id = ?1", params![run_id])
                        .with_context(|| {
                            format!(
                                "Failed to remove retained run history of removed declarative cron job '{run_id}'"
                            )
                        })?;
                }
            }
        }

        for (id, decl) in decls {
            let schedule = convert_schedule_decl(&decl.schedule)?;
            let expression = schedule_cron_expression(&schedule).unwrap_or_default();
            let schedule_json = serde_json::to_string(&schedule)?;
            let job_type = &decl.job_type;
            // Persist the canonical enum, not the raw config string. `try_parse`
            // trims and lowercases; the stored-row `parse` path does not, so a
            // value like `"  MAIN  "` would otherwise reload as Isolated.
            let session_target = match decl.session_target.as_deref() {
                Some(raw) => SessionTarget::try_parse(raw).map_err(|err| {
                    anyhow::Error::msg(format!("Declarative cron job '{id}': {err}"))
                })?,
                None => SessionTarget::Isolated,
            };
            let session_target = session_target.as_str();
            let delivery = match &decl.delivery {
                Some(d) => convert_delivery_decl(d),
                None => DeliveryConfig::default(),
            };
            let delivery_json = serde_json::to_string(&delivery)?;
            let allowed_tools_json = encode_allowed_tools(decl.allowed_tools.as_ref())?;
            let command = decl.command.as_deref().unwrap_or("");
            let delete_after_run = matches!(decl.schedule, CronScheduleDecl::At { .. });
            let owner = config.agent_for_cron_job(id);
            let digest = owner
                .map(|owner| declaration_digest(decl, owner))
                .transpose()?;

            // Check if job already exists.
            let exists: bool = tx
                .prepare("SELECT COUNT(*) FROM cron_jobs WHERE id = ?1")?
                .query_row(params![id], |row| row.get::<_, i64>(0))
                .map(|c| c > 0)?;

            if exists {
                // Repoint the live row and its receipt together so scoped
                // reads and writes agree with scheduler admission.
                if let Some(owner) = owner {
                    let previous: Option<String> = tx.query_row(
                        "SELECT agent_alias FROM cron_jobs WHERE id = ?1",
                        params![id],
                        |row| row.get(0),
                    )?;
                    if previous.as_deref() != Some(owner) {
                        // The last-run fields are visible in the new owner's
                        // listing. Clear them in the same write as the transfer;
                        // run history keeps its separately recorded owner.
                        tx.execute(
                            "UPDATE cron_jobs
                             SET agent_alias = ?1, last_run = NULL,
                                 last_status = NULL, last_output = NULL
                             WHERE id = ?2",
                            params![owner, id],
                        )?;
                    }
                }
                // Update existing declarative job — preserve runtime state
                // (next_run, last_run, last_status, last_output, created_at).
                // Only update the schedule's next_run if the schedule itself changed.
                // The one exception is `last_output` of a job that loses its
                // conversation binding here: it may repeat that conversation,
                // so it goes with the binding.
                let (current_schedule_raw, skipped_digest) = tx.query_row(
                    "SELECT schedule, skipped_occurrence_digest FROM cron_jobs WHERE id = ?1",
                    [id],
                    |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, Option<String>>(1)?,
                        ))
                    },
                )?;
                let schedule_changed = current_schedule_raw.as_deref() != Some(&schedule_json);
                // A clean skip consumes this one-shot occurrence. Reconcile
                // the same receipt without implicitly rearming it. A changed
                // declaration or an explicit resume can arm it again.
                let keep_disabled =
                    delete_after_run && skipped_digest.is_some() && skipped_digest == digest;
                if !keep_disabled && skipped_digest.is_some() {
                    tx.execute(
                        "UPDATE cron_jobs SET skipped_occurrence_digest = NULL WHERE id = ?1",
                        [id],
                    )?;
                }

                if schedule_changed {
                    let next_run = next_run_for_schedule(&schedule, now)?;
                    tx.execute(
                        "UPDATE cron_jobs
                         SET expression = ?1, command = ?2, schedule = ?3, job_type = ?4,
                             prompt = ?5, name = ?6, session_target = ?7, model = ?8,
                             enabled = ?9, delivery = ?10, delete_after_run = ?11,
                             allowed_tools = ?12, source = 'declarative', next_run = ?13,
                             uses_memory = ?14, conversation_binding = NULL,
                             last_output = CASE WHEN conversation_binding IS NULL
                                 THEN last_output ELSE NULL END
                         WHERE id = ?15",
                        params![
                            expression,
                            command,
                            schedule_json,
                            job_type,
                            decl.prompt,
                            decl.name,
                            session_target,
                            decl.model,
                            i32::from(decl.enabled && !keep_disabled),
                            delivery_json,
                            i32::from(delete_after_run),
                            allowed_tools_json,
                            next_run.to_rfc3339(),
                            i32::from(decl.uses_memory),
                            id,
                        ],
                    )
                    .with_context(|| format!("Failed to update declarative cron job '{id}'"))?;
                } else {
                    tx.execute(
                        "UPDATE cron_jobs
                         SET expression = ?1, command = ?2, schedule = ?3, job_type = ?4,
                             prompt = ?5, name = ?6, session_target = ?7, model = ?8,
                             enabled = ?9, delivery = ?10, delete_after_run = ?11,
                             allowed_tools = ?12, source = 'declarative',
                             uses_memory = ?13, conversation_binding = NULL,
                             last_output = CASE WHEN conversation_binding IS NULL
                                 THEN last_output ELSE NULL END
                         WHERE id = ?14",
                        params![
                            expression,
                            command,
                            schedule_json,
                            job_type,
                            decl.prompt,
                            decl.name,
                            session_target,
                            decl.model,
                            i32::from(decl.enabled && !keep_disabled),
                            delivery_json,
                            i32::from(delete_after_run),
                            allowed_tools_json,
                            i32::from(decl.uses_memory),
                            id,
                        ],
                    )
                    .with_context(|| format!("Failed to update declarative cron job '{id}'"))?;
                }

                updated_ids.push(id.clone());
            } else {
                // Reverse-resolve the owning agent from
                // `[agents.<x>].cron_jobs` membership. A declarative entry
                // that no enabled agent claims, or that more than one claims,
                // is skipped with a warning rather than bound to a magic or
                // arbitrary alias that execution would then honor.
                let Some(agent_alias) = owner else {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"job_id": id})),
                        "Skipping declarative cron job: exactly one enabled [agents.<x>].cron_jobs entry must claim this id"
                    );
                    continue;
                };
                let next_run = next_run_for_schedule(&schedule, now)?;
                // A declarative id is a stable, operator-chosen config key
                // that can be reassigned to a different agent. Quarantined
                // history under this id (owner unknown, job gone) must not
                // be resurrected into the NEW job's owner scope through the
                // live-job arm of the owner-scoped read — purge it before
                // the job row exists.
                tx.execute(
                    "DELETE FROM cron_runs
                     WHERE job_id = ?1 AND owner_agent IS NULL
                       AND NOT EXISTS (SELECT 1 FROM cron_jobs j WHERE j.id = ?1)",
                    params![id],
                )
                .with_context(|| {
                    format!("Failed to purge quarantined history for reassigned cron id '{id}'")
                })?;
                tx.execute(
                    "INSERT INTO cron_jobs (
                        id, expression, command, schedule, job_type, prompt, name,
                        session_target, model, enabled, delivery, delete_after_run,
                        allowed_tools, source, uses_memory, agent_alias, created_at, next_run
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 'declarative', ?14, ?15, ?16, ?17)",
                    params![
                        id,
                        expression,
                        command,
                        schedule_json,
                        job_type,
                        decl.prompt,
                        decl.name,
                        session_target,
                        decl.model,
                        i32::from(decl.enabled),
                        delivery_json,
                        i32::from(delete_after_run),
                        allowed_tools_json,
                        i32::from(decl.uses_memory),
                        agent_alias,
                        now.to_rfc3339(),
                        next_run.to_rfc3339(),
                    ],
                )
                .with_context(|| {
                    format!("Failed to insert declarative cron job '{id}'")
                })?;

                inserted_ids.push(id.clone());
            }
            tx.execute(
                "UPDATE cron_jobs SET declaration_digest = ?1 WHERE id = ?2 AND source = 'declarative'",
                params![digest, id],
            ).with_context(|| format!("Failed to stamp cron declaration receipt for '{id}'"))?;
        }

        tx.commit()
            .context("Failed to commit declarative cron reconciliation")?;
        for id in removed_ids {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({"job_id": id})),
                "Removed declarative cron job no longer in config"
            );
        }
        for id in updated_ids {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({"job_id": id})),
                "Updated declarative cron job"
            );
        }
        for id in inserted_ids {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({"job_id": id})),
                "Inserted declarative cron job from config"
            );
        }
        Ok(())
    })
}

/// Validate a declarative cron job definition.
fn validate_decl(id: &str, decl: &zeroclaw_config::schema::CronJobDecl) -> Result<()> {
    if id.trim().is_empty() {
        anyhow::bail!("Declarative cron job has empty id");
    }

    match decl.job_type.to_lowercase().as_str() {
        "shell" => {
            if decl.command.as_deref().is_none_or(|c| c.trim().is_empty()) {
                anyhow::bail!(
                    "Declarative cron job '{id}': shell job requires a non-empty 'command'"
                );
            }
        }
        "agent" => {
            if decl.prompt.as_deref().is_none_or(|p| p.trim().is_empty()) {
                anyhow::bail!(
                    "Declarative cron job '{id}': agent job requires a non-empty 'prompt'"
                );
            }
            if decl.shell_output_format != zeroclaw_config::schema::CronShellOutputFormat::default()
            {
                anyhow::bail!(
                    "Declarative cron job '{id}': shell_output_format is shell-only and cannot be set on an agent job"
                );
            }
        }
        other => {
            anyhow::bail!(
                "Declarative cron job '{id}': invalid job_type '{other}', expected 'shell' or 'agent'"
            );
        }
    }

    if let Some(raw) = decl.session_target.as_deref() {
        SessionTarget::try_parse(raw)
            .map_err(|err| anyhow::Error::msg(format!("Declarative cron job '{id}': {err}")))?;
    }

    Ok(())
}

/// Convert a `CronScheduleDecl` to the runtime `Schedule` type.
fn convert_schedule_decl(decl: &zeroclaw_config::schema::CronScheduleDecl) -> Result<Schedule> {
    use zeroclaw_config::schema::CronScheduleDecl;
    match decl {
        CronScheduleDecl::Cron { expr, tz } => Ok(Schedule::Cron {
            expr: expr.clone(),
            tz: tz.clone(),
        }),
        CronScheduleDecl::Every { every_ms } => Ok(Schedule::Every {
            every_ms: *every_ms,
        }),
        CronScheduleDecl::At { at } => {
            let parsed = DateTime::parse_from_rfc3339(at)
                .with_context(|| {
                    format!("Invalid RFC3339 timestamp in declarative cron 'at': {at}")
                })?
                .with_timezone(&Utc);
            Ok(Schedule::At { at: parsed })
        }
    }
}

/// Convert a `DeliveryConfigDecl` to the runtime `DeliveryConfig`.
fn convert_delivery_decl(decl: &zeroclaw_config::schema::DeliveryConfigDecl) -> DeliveryConfig {
    DeliveryConfig {
        mode: decl.mode.clone(),
        channel: decl.channel.clone(),
        to: decl.to.clone(),
        thread_id: decl.thread_id.clone(),
        best_effort: decl.best_effort,
        unfurl_links: decl.unfurl_links,
        unfurl_media: decl.unfurl_media,
    }
}

fn add_column_if_missing(conn: &Connection, table: &str, name: &str, sql_type: &str) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let col_name: String = row.get(1)?;
        if col_name == name {
            return Ok(());
        }
    }
    // Drop the statement/rows before executing ALTER to release any locks
    drop(rows);
    drop(stmt);

    // Tolerate "duplicate column name" errors to handle the race where
    // another process adds the column between our PRAGMA check and ALTER.
    match conn.execute(
        &format!("ALTER TABLE {table} ADD COLUMN {name} {sql_type}"),
        [],
    ) {
        Ok(_) => Ok(()),
        Err(rusqlite::Error::SqliteFailure(err, Some(ref msg)))
            if msg.contains("duplicate column name") =>
        {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(
                        ::serde_json::json!({"error": format!("{}", err), "table": table, "name": name})
                    ),
                "Column already exists (concurrent migration)"
            );
            Ok(())
        }
        Err(e) => Err(e).with_context(|| format!("Failed to add {table}.{name}")),
    }
}

fn cron_db_path(config: &Config) -> std::path::PathBuf {
    config.data_dir.join("cron").join("jobs.db")
}

// Read paths must not create the cron directory or jobs.db. If the DB already
// exists, however, reads still need the lightweight schema/migration ensure
// step before selecting columns added by newer releases.
fn with_read_connection<T>(
    config: &Config,
    f: impl FnOnce(&Connection) -> Result<T>,
) -> Result<Option<T>> {
    with_existing_initialized_connection(config, f)
}

fn with_existing_initialized_connection<T>(
    config: &Config,
    f: impl FnOnce(&Connection) -> Result<T>,
) -> Result<Option<T>> {
    let db_path = cron_db_path(config);
    if !db_path.exists() {
        return Ok(None);
    }

    let mut conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("Failed to open existing cron DB: {}", db_path.display()))?;
    initialize_schema(&mut conn, config)?;

    f(&conn).map(Some)
}

pub(crate) fn with_initialized_connection<T>(
    config: &Config,
    f: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    let db_path = cron_db_path(config);
    #[cfg(any(test, feature = "test-util"))]
    {
        let mut counts = WRITE_CONNECTION_COUNTS_FOR_TESTS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(count) = counts.get_mut(&db_path) {
            *count += 1;
        }
    }

    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create cron directory: {}", parent.display()))?;
    }

    let mut conn = Connection::open(&db_path)
        .with_context(|| format!("Failed to open cron DB: {}", db_path.display()))?;
    initialize_schema(&mut conn, config)?;
    #[cfg(any(test, feature = "test-util"))]
    install_patch_writer_wait_handler(&mut conn)?;

    f(&conn)
}

/// Access the initialized store only in cross-crate lifecycle tests.
#[cfg(any(test, feature = "test-util"))]
pub fn with_initialized_connection_for_test<T>(
    config: &Config,
    f: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    with_initialized_connection(config, f)
}

fn apply_run_completion_state(
    conn: &Connection,
    config: &Config,
    job: &CronJob,
    job_state_at: DateTime<Utc>,
    status: &str,
    output: Option<&str>,
    ties_output: bool,
    action: RunCompletionAction,
) -> Result<()> {
    let bounded_output = output.map(truncate_cron_output);
    // A declaration may change while the hook runs. Record the receipt of
    // the admitted declaration, not a newer receipt on the live row.
    let skipped_receipt = if action == RunCompletionAction::Disable
        && status == "skipped_precondition"
        && job.source == "declarative"
    {
        config_declaration_digest_for_job(config, job)?
    } else {
        None
    };

    match action {
        RunCompletionAction::Reschedule => {
            let next_run = next_run_for_schedule(&job.schedule, job_state_at)?;
            let changed = conn
                .execute(
                    &format!(
                        "UPDATE cron_jobs
                         SET next_run = :next_run, last_run = :last_run, last_status = :status,
                             last_output = {LAST_OUTPUT_AFTER_RUN}
                         WHERE id = :id"
                    ),
                    rusqlite::named_params! {
                        ":next_run": next_run.to_rfc3339(),
                        ":last_run": job_state_at.to_rfc3339(),
                        ":status": status,
                        ":ties_output": ties_output,
                        ":output": bounded_output.as_deref(),
                        ":id": job.id,
                    },
                )
                .context("Failed to update cron job run state")?;
            if changed == 0 {
                anyhow::bail!("Cron job '{}' not found", job.id);
            }
        }
        RunCompletionAction::Disable => {
            let changed = conn
                .execute(
                    &format!(
                        "UPDATE cron_jobs
                         SET enabled = 0, last_run = :last_run, last_status = :status,
                             last_output = {LAST_OUTPUT_AFTER_RUN},
                             skipped_occurrence_digest = CASE
                                 WHEN :status = 'skipped_precondition' AND source = 'declarative'
                                 THEN :skipped_receipt ELSE NULL END
                         WHERE id = :id"
                    ),
                    rusqlite::named_params! {
                        ":last_run": job_state_at.to_rfc3339(),
                        ":status": status,
                        ":ties_output": ties_output,
                        ":output": bounded_output.as_deref(),
                        ":skipped_receipt": skipped_receipt,
                        ":id": job.id,
                    },
                )
                .context("Failed to disable completed one-shot cron job")?;
            if changed == 0 {
                anyhow::bail!("Cron job '{}' not found", job.id);
            }
        }
        RunCompletionAction::Delete => {
            // Deletes the JOB only: the run row inserted moments earlier in
            // this same transaction survives as the one-shot's durable
            // record (status, outcome triple, provenance).
            let changed = conn
                .execute("DELETE FROM cron_jobs WHERE id = ?1", params![job.id])
                .context("Failed to delete completed one-shot cron job")?;
            if changed == 0 {
                anyhow::bail!("Cron job '{}' not found", job.id);
            }
        }
    }

    Ok(())
}

/// Prepare a freshly opened connection: pragmas, schema, and every required
/// recovery and data migration. Store operations run only after this
/// returns `Ok`, so a failure here — including lock contention that
/// outlasts the busy window in ANY phase — refuses the operation before it
/// starts rather than letting it run against an incompletely recovered or
/// migrated database.
///
/// Every phase is safe to repeat and runs on each open, so lock contention
/// in any of them retries the whole preparation until one shared deadline.
/// That covers the statements SQLite refuses at once without consulting the
/// busy handler: a schema read overtaken by another connection's commit
/// before its write. Every lock wait during preparation, in any phase and
/// any statement, ends at that same deadline, so a writer that outlasts the
/// window is still refused once, at the window.
fn initialize_schema(conn: &mut Connection, config: &Config) -> Result<()> {
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_millis(CRON_BUSY_TIMEOUT_MS);
    let _window = PreparationWindow::open(conn, deadline)?;
    loop {
        let err = match apply_schema_and_migrations(conn, config, deadline) {
            Ok(()) => {
                // The operation that follows gets its own full window.
                conn.busy_timeout(std::time::Duration::from_millis(CRON_BUSY_TIMEOUT_MS))
                    .context("Failed to set cron DB busy timeout")?;
                return Ok(());
            }
            Err(err) => err,
        };
        let contended = err
            .chain()
            .filter_map(|cause| cause.downcast_ref::<rusqlite::Error>())
            .any(is_lock_contention);
        if !contended {
            return Err(err);
        }
        if std::time::Instant::now() >= deadline {
            return Err(err.context(MIGRATION_CONTENTION_CONTEXT));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Holds the preparation window open: while it lives, every SQLite lock
/// wait on the connection ends at the deadline it was opened with. Dropping
/// it clears the thread's deadline, so the handler stops waiting at once if
/// the connection outlives a failed preparation.
struct PreparationWindow;

impl PreparationWindow {
    fn open(conn: &mut Connection, deadline: std::time::Instant) -> Result<Self> {
        PREPARATION_DEADLINE.set(Some(deadline));
        let window = Self;
        conn.busy_handler(Some(wait_within_preparation_window))
            .context("Failed to set cron DB busy handler")?;
        Ok(window)
    }
}

impl Drop for PreparationWindow {
    fn drop(&mut self) {
        PREPARATION_DEADLINE.set(None);
    }
}

/// SQLite busy handler for connection preparation: keep waiting in short
/// steps until the thread's preparation deadline, then give up.
fn wait_within_preparation_window(_attempt: i32) -> bool {
    let Some(deadline) = PREPARATION_DEADLINE.get() else {
        return false;
    };
    let now = std::time::Instant::now();
    if now >= deadline {
        return false;
    }
    std::thread::sleep((deadline - now).min(std::time::Duration::from_millis(5)));
    true
}

fn apply_schema_and_migrations(
    conn: &Connection,
    config: &Config,
    deadline: std::time::Instant,
) -> Result<()> {
    // Wait for a competing writer instead of failing on first contention,
    // and WAL so readers never block a migration commit — as the SOP, task,
    // cert, and ACP stores do. Unlike them, synchronous stays FULL: a commit
    // lost to power failure here can re-run a one-shot job's side effect or
    // resurrect a removed job, so cron keeps the pre-WAL durability.
    // The busy handler `initialize_schema` installed covers every phase
    // below; contention that outlasts the window fails the open closed.
    conn.execute_batch("PRAGMA synchronous = FULL;")
        .context("Failed to set cron DB connection pragmas")?;
    enable_wal(conn, deadline)?;

    // Before anything references cron_runs: in the between-DROP-and-RENAME
    // state an interrupted (predecessor, non-atomic) rebuild leaves behind,
    // the stranded working table is the ONLY holder of the run history, and
    // creating cron_runs first would fork the history away from it. The
    // beside-cron_runs stranded state is instead merged later, once the
    // additive migrations guarantee every stranded column exists.
    recover_stranded_cron_runs_table(conn)?;

    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         CREATE TABLE IF NOT EXISTS cron_jobs (
            id               TEXT PRIMARY KEY,
            expression       TEXT NOT NULL,
            command          TEXT NOT NULL,
            schedule         TEXT,
            job_type         TEXT NOT NULL DEFAULT 'shell',
            prompt           TEXT,
            name             TEXT,
            session_target   TEXT NOT NULL DEFAULT 'isolated',
            model            TEXT,
            enabled          INTEGER NOT NULL DEFAULT 1,
            delivery         TEXT,
            delete_after_run INTEGER NOT NULL DEFAULT 0,
            allowed_tools    TEXT,
            created_at       TEXT NOT NULL,
            next_run         TEXT NOT NULL,
            last_run         TEXT,
            last_status      TEXT,
            last_output      TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_cron_jobs_next_run ON cron_jobs(next_run);

        CREATE TABLE IF NOT EXISTS cron_runs (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            job_id      TEXT NOT NULL,
            started_at  TEXT NOT NULL,
            finished_at TEXT NOT NULL,
            status      TEXT NOT NULL,
            output      TEXT,
            duration_ms INTEGER,
            execution   TEXT,
            delivery    TEXT,
            persistence TEXT,
            principal   TEXT,
            executing_agent TEXT,
            job_source  TEXT,
            owner_agent TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_cron_runs_job_id ON cron_runs(job_id);
        CREATE INDEX IF NOT EXISTS idx_cron_runs_started_at ON cron_runs(started_at);
        CREATE INDEX IF NOT EXISTS idx_cron_runs_job_started ON cron_runs(job_id, started_at);",
    )
    .context("Failed to initialize cron schema")?;

    add_column_if_missing(conn, "cron_jobs", "schedule", "TEXT")?;
    add_column_if_missing(
        conn,
        "cron_jobs",
        "job_type",
        "TEXT NOT NULL DEFAULT 'shell'",
    )?;
    add_column_if_missing(conn, "cron_jobs", "prompt", "TEXT")?;
    add_column_if_missing(conn, "cron_jobs", "name", "TEXT")?;
    add_column_if_missing(
        conn,
        "cron_jobs",
        "session_target",
        "TEXT NOT NULL DEFAULT 'isolated'",
    )?;
    add_column_if_missing(conn, "cron_jobs", "model", "TEXT")?;
    add_column_if_missing(conn, "cron_jobs", "enabled", "INTEGER NOT NULL DEFAULT 1")?;
    add_column_if_missing(conn, "cron_jobs", "delivery", "TEXT")?;
    add_column_if_missing(
        conn,
        "cron_jobs",
        "delete_after_run",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    add_column_if_missing(conn, "cron_jobs", "allowed_tools", "TEXT")?;
    add_column_if_missing(conn, "cron_jobs", "source", "TEXT DEFAULT 'imperative'")?;
    add_column_if_missing(conn, "cron_jobs", "declaration_digest", "TEXT")?;
    add_column_if_missing(conn, "cron_jobs", "skipped_occurrence_digest", "TEXT")?;
    add_column_if_missing(
        conn,
        "cron_jobs",
        "uses_memory",
        "INTEGER NOT NULL DEFAULT 1",
    )?;
    // Rows written before the column existed get an empty alias; the
    // scheduler treats those as orphans (skip with warning) rather than
    // coercing them to a magic alias.
    add_column_if_missing(conn, "cron_jobs", "agent_alias", "TEXT NOT NULL DEFAULT ''")?;
    // In-flight execution lock: RFC3339 timestamp of when a run claimed this job,
    // or NULL when idle. `due_jobs`/`all_overdue_jobs` skip locked rows so a job that
    // runs longer than the poll interval cannot be launched again while still in
    // flight (see `claim_job`/`release_job`).
    add_column_if_missing(conn, "cron_jobs", "locked_at", "TEXT")?;
    // Agent-triggered claims also carry an opaque per-execution token. Startup
    // recovery preserves only tokens whose manual-run guards are still live in
    // this process; all other locks are eligible for cleanup.
    add_column_if_missing(conn, "cron_jobs", "lock_token", "TEXT")?;
    // The conversation an agent job was created from, as serialized
    // `ConversationBinding` JSON, or NULL when none was recorded. Read only
    // by the scheduler for `session_target = "main"` runs.
    add_column_if_missing(conn, "cron_jobs", "conversation_binding", "TEXT")?;
    add_column_if_missing(
        conn,
        "cron_jobs",
        "shell_output_format",
        "TEXT NOT NULL DEFAULT 'wrapped'",
    )?;

    // The separated run-outcome triple beside the derived `status` rollup.
    // Nullable: rows written before these columns existed stay NULL, which
    // reads as "not recorded" rather than being backfilled with a guess.
    add_column_if_missing(conn, "cron_runs", "execution", "TEXT")?;
    add_column_if_missing(conn, "cron_runs", "delivery", "TEXT")?;
    add_column_if_missing(conn, "cron_runs", "persistence", "TEXT")?;
    // Immutable run provenance: the stamped initiating principal (verbatim
    // JSON) and the executing agent's alias at time of action. Nullable:
    // pre-existing rows read back as absent, never backfilled.
    add_column_if_missing(conn, "cron_runs", "principal", "TEXT")?;
    add_column_if_missing(conn, "cron_runs", "executing_agent", "TEXT")?;
    add_column_if_missing(conn, "cron_runs", "job_source", "TEXT")?;
    // Durable CURRENT cleanup owner of a run row: stamped at insert and
    // re-pointed by renames, unlike the immutable historical
    // executing_agent, so owner-scoped deletion can always find retained
    // rows whose job is gone.
    add_column_if_missing(conn, "cron_runs", "owner_agent", "TEXT")?;

    merge_stranded_cron_runs_rows(conn)?;
    drop_cron_runs_job_fk(conn)?;
    recover_config_only_ownership(conn, config)?;
    run_ownership_migration(conn)?;
    run_skipped_occurrence_migration(conn)?;

    #[cfg(feature = "plugins-wasm")]
    super::outbox::initialize_schema(conn)?;

    Ok(())
}

/// How long a cron connection waits for a competing writer.
const CRON_BUSY_TIMEOUT_MS: u64 = 5000;

/// Switch the connection to WAL, waiting out contention like every other
/// phase. While a new database file is still in rollback-journal mode, SQLite
/// fails the switch at once if another connection holds a lock, without
/// consulting the busy handler, so two connections opening a fresh file
/// together refused one of them immediately. Once the file is in WAL mode
/// the switch is a no-op and never contends.
fn enable_wal(conn: &Connection, deadline: std::time::Instant) -> Result<()> {
    loop {
        match conn.query_row("PRAGMA journal_mode = WAL", [], |row| {
            row.get::<_, String>(0)
        }) {
            Ok(_) => return Ok(()),
            Err(err) if is_lock_contention(&err) && std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(err) => return Err(err).context("Failed to set cron DB journal mode"),
        }
    }
}

/// True when SQLite reports lock contention with another connection.
fn is_lock_contention(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(e, _)
            if e.code == rusqlite::ErrorCode::DatabaseBusy
                || e.code == rusqlite::ErrorCode::DatabaseLocked
    )
}

/// Context added at the `initialize_schema` boundary when lock contention
/// defeated any preparation phase: the caller's operation was refused
/// before it started and is safe to retry once the competing writer
/// finishes.
const MIGRATION_CONTENTION_CONTEXT: &str = concat!(
    "cron database is locked by another process while required recovery or migration is ",
    "incomplete; the operation was not started and can be retried"
);

#[cfg(any(test, feature = "test-util"))]
fn install_patch_writer_wait_handler(conn: &mut Connection) -> Result<()> {
    if PATCH_WRITER_WAIT.with(|sender| sender.borrow().is_some()) {
        conn.busy_handler(Some(|attempt| {
            if PATCH_WRITER_ACTIVE.get() {
                PATCH_WRITER_WAIT.with(|sender| {
                    if let Some(sender) = sender.borrow_mut().take() {
                        let _ = sender.send(());
                    }
                });
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            attempt < 500
        }))?;
    }
    Ok(())
}

/// Begin an IMMEDIATE transaction for a recovery or migration write, or for
/// a job update that reads the row it writes: the write lock is taken up
/// front, so the busy timeout applies to acquiring it — unlike a deferred
/// transaction's read-to-write upgrade, which SQLite fails immediately
/// without consulting the busy handler.
fn begin_immediate<'c>(conn: &'c Connection, phase: &str) -> Result<Transaction<'c>> {
    #[cfg(any(test, feature = "test-util"))]
    let previous = PATCH_WRITER_ACTIVE.replace(phase == "job patch");
    let result = Transaction::new_unchecked(conn, TransactionBehavior::Immediate);
    #[cfg(any(test, feature = "test-util"))]
    PATCH_WRITER_ACTIVE.set(previous);
    result.with_context(|| format!("Failed to begin cron {phase} transaction"))
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    let count: i64 = conn
        .prepare("SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1")?
        .query_row(params![name], |row| row.get(0))?;
    Ok(count > 0)
}

/// `PRAGMA user_version` step claimed by the one-time run-history ownership
/// migration. The cron database's marker is a monotonic ladder: a future data
/// migration claims the next integer and gates on `< its step`, never reusing
/// or lowering an earlier one. Each migration's data and marker commit together;
/// additive schema columns may exist before their data migration runs.
///
/// Ownership recovered from configuration deliberately does NOT advance this
/// marker: `recover_config_only_ownership` runs on every open, because a claim
/// can become resolvable at any later time.
const CRON_OWNERSHIP_MIGRATION_VERSION: i64 = 1;

/// Whether the ownership data migration has reached the current step.
fn ownership_migration_complete(conn: &Connection) -> Result<bool> {
    let migrated: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .context("Failed to read cron DB migration marker")?;
    Ok(migrated >= CRON_OWNERSHIP_MIGRATION_VERSION)
}

/// Recover ownership that lives only in configuration (the unique-claimant
/// rule of `Config::agent_for_cron_job`; contested, disabled-only and
/// unclaimed ids keep an empty alias), on every open rather than once: a
/// claim can become resolvable long after the upgrade (an agent re-enabled, a
/// contested id disambiguated, a claim added), and nothing else ever writes
/// `agent_alias` onto an existing row. The probe reads only `cron_jobs`, which
/// holds one row per scheduled job, and the write lock is taken only when at
/// least one unowned row actually resolves — a permanently unowned row must not
/// cost every open a write transaction.
fn recover_config_only_ownership(conn: &Connection, config: &Config) -> Result<()> {
    let resolvable: Vec<(String, &str)> = unowned_job_ids(conn)?
        .into_iter()
        .filter_map(|id| config.agent_for_cron_job(&id).map(|owner| (id, owner)))
        .collect();
    if resolvable.is_empty() {
        return Ok(());
    }

    let tx = begin_immediate(conn, "config ownership recovery")?;
    let mut stamped = 0usize;
    for (id, owner) in resolvable {
        let changed = tx
            .execute(
                "UPDATE cron_jobs SET agent_alias = ?2
                 WHERE id = ?1 AND (agent_alias IS NULL OR trim(agent_alias) = '')",
                params![id, owner],
            )
            .context("Failed to stamp the config-resolved owner on a legacy cron job")?;
        if changed == 0 {
            continue;
        }
        // The job's own unowned history gets the same owner immediately, so a
        // later completion-time auto-delete cannot strand it: once the job row
        // is gone, nothing can resolve that ownership again.
        tx.execute(
            "UPDATE cron_runs SET owner_agent = ?2 WHERE job_id = ?1 AND owner_agent IS NULL",
            params![id, owner],
        )
        .context("Failed to stamp run-history ownership recovered from config")?;
        stamped += 1;
    }
    tx.commit()
        .context("Failed to commit config ownership recovery")?;

    if stamped > 0 {
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_category(::zeroclaw_log::EventCategory::Cron)
                .with_attrs(::serde_json::json!({"count": stamped})),
            "cron jobs owned only through config membership were stamped with their owner"
        );
    }
    Ok(())
}

/// Ids of jobs carrying no stored owner. A non-text id (SQLite does not
/// enforce the declared type of a `TEXT PRIMARY KEY`) is skipped rather than
/// failing the open: one malformed row must not make every cron read and write
/// unusable.
fn unowned_job_ids(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn
        .prepare("SELECT id FROM cron_jobs WHERE agent_alias IS NULL OR trim(agent_alias) = ''")?;
    let ids = stmt
        .query_map([], |row| row.get::<_, rusqlite::types::Value>(0))?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter_map(|value| match value {
            rusqlite::types::Value::Text(id) => Some(id),
            _ => None,
        })
        .collect();
    Ok(ids)
}

/// One-time ownership migration for rows written before the cleanup owner
/// existed, gated on the persisted completion marker so no per-open scan
/// is paid afterwards. The body is idempotent (it touches only NULL-owner
/// rows), so an interrupted attempt re-runs to completion on a later open.
/// Contention past the busy timeout fails the open: an operation is never
/// authorized against a database whose ownership migration has not
/// provably completed.
///
/// A NULL-owner row whose job is LIVE has an unambiguous current owner:
/// the job row itself (renames update it). Stamp those. A NULL-owner row
/// with NO live job is different — the immutable executing_agent cannot
/// stand in for the current owner (a pre-owner-schema rename updated only
/// live jobs, and a reused alias may denote a different agent), so those
/// rows are QUARANTINED: no agent-scoped read, skipped by the owner
/// cascade. They can still be removed by job id through remove_job, and a
/// declarative id being reassigned purges them before the new job exists.
fn run_ownership_migration(conn: &Connection) -> Result<()> {
    if ownership_migration_complete(conn)? {
        return Ok(());
    }

    let tx = begin_immediate(conn, "ownership migration")?;
    // Re-checked under the write lock: a concurrent open may have
    // completed the migration while we waited for the transaction.
    if ownership_migration_complete(&tx)? {
        return Ok(());
    }
    // A fresh database — and one whose rows were all stamped at insert —
    // has nothing to migrate: skip the scans and just record completion.
    let needs_data_pass: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM cron_runs WHERE owner_agent IS NULL)",
            [],
            |row| row.get(0),
        )
        .context("Failed to probe for unmigrated run-history rows")?;
    if needs_data_pass {
        tx.execute(
            "UPDATE cron_runs
             SET owner_agent = (SELECT j.agent_alias FROM cron_jobs j
                                WHERE j.id = cron_runs.job_id)
             WHERE owner_agent IS NULL
               AND EXISTS (SELECT 1 FROM cron_jobs j
                           WHERE j.id = cron_runs.job_id
                             AND j.agent_alias IS NOT NULL
                             AND j.agent_alias != '')",
            [],
        )
        .context("Failed to stamp run-history ownership from live jobs")?;
    }
    tx.execute_batch(&format!(
        "PRAGMA user_version = {CRON_OWNERSHIP_MIGRATION_VERSION}"
    ))
    .context("Failed to record the ownership migration marker")?;
    tx.commit()
        .context("Failed to commit the ownership migration")?;

    if needs_data_pass {
        warn_if_quarantined(conn)?;
    }
    Ok(())
}

/// Preserve disabled one-shot rows written by earlier builds. Their latest
/// summary and bounded history cannot prove whether a manual run overwrote a
/// scheduled skip, so migration conservatively requires an explicit resume or
/// declaration change for any disabled declarative one-shot with a receipt.
fn run_skipped_occurrence_migration(conn: &Connection) -> Result<()> {
    const VERSION: i64 = 2;
    let current: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current >= VERSION {
        return Ok(());
    }
    let tx = begin_immediate(conn, "skipped occurrence migration")?;
    let current: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current >= VERSION {
        return Ok(());
    }
    let has_disabled: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM cron_jobs
         WHERE source = 'declarative' AND enabled = 0 AND delete_after_run = 1
           AND declaration_digest IS NOT NULL AND skipped_occurrence_digest IS NULL)",
        [],
        |row| row.get(0),
    )?;
    if has_disabled {
        tx.execute(
            "UPDATE cron_jobs SET skipped_occurrence_digest = declaration_digest
             WHERE source = 'declarative' AND enabled = 0 AND delete_after_run = 1
               AND declaration_digest IS NOT NULL AND skipped_occurrence_digest IS NULL",
            [],
        )
        .context("Failed to preserve legacy disabled declarative one-shots")?;
    }
    tx.execute_batch(&format!("PRAGMA user_version = {VERSION}"))
        .context("Failed to record skipped occurrence migration")?;
    tx.commit()
        .context("Failed to commit skipped occurrence migration")
}

/// Emit the operator-facing notice for run-history rows whose current
/// ownership is unreconstructible. Worded as standing state, not an event,
/// because the migration can legitimately re-run over a database an earlier
/// build already migrated (it never wrote the marker) and re-observe the
/// same rows.
fn warn_if_quarantined(conn: &Connection) -> Result<()> {
    let quarantined: i64 = conn
        .query_row(
            "SELECT count(*) FROM cron_runs r
             WHERE r.owner_agent IS NULL
               AND NOT EXISTS (SELECT 1 FROM cron_jobs j WHERE j.id = r.job_id)",
            [],
            |row| row.get(0),
        )
        .context("Failed to count quarantined run-history rows")?;
    if quarantined > 0 {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_category(::zeroclaw_log::EventCategory::Cron)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({"count": quarantined})),
            "cron run history rows have unreconstructible ownership and are quarantined (no agent-scoped access; removable by job id)"
        );
    }
    Ok(())
}

/// Complete the between-DROP-and-RENAME state an interrupted non-atomic
/// (predecessor) `cron_runs` rebuild can leave behind: the working table
/// exists and `cron_runs` does not, so the working table IS the run
/// history. Runs before schema creation or column migration ever
/// references `cron_runs`, because recreating the table first would strand
/// that history. Columns the stranded table predates are added by the
/// additive migration that follows.
///
/// The other stranded shape — a working table beside a live `cron_runs` —
/// is handled by `merge_stranded_cron_runs_rows` after the additive
/// migrations instead, where the live table is guaranteed to carry every
/// stranded column.
fn recover_stranded_cron_runs_table(conn: &Connection) -> Result<()> {
    // Only the sole-working-table state is this phase's to lock for; the
    // beside-table state belongs to the later merge.
    if !table_exists(conn, "cron_runs_no_fk")? || table_exists(conn, "cron_runs")? {
        return Ok(());
    }
    let tx = begin_immediate(conn, "stranded-table rename recovery")?;
    // Re-checked under the write lock: a concurrent open may have finished
    // the recovery between the probe above and here — a verified
    // completion, unlike contention, which fails the open.
    if !table_exists(&tx, "cron_runs_no_fk")? || table_exists(&tx, "cron_runs")? {
        return Ok(());
    }
    tx.execute_batch("ALTER TABLE cron_runs_no_fk RENAME TO cron_runs;")
        .context("Failed to finish interrupted cron_runs rebuild")?;
    tx.commit()
        .context("Failed to commit cron_runs rebuild recovery")
}

/// Merge a working table stranded BESIDE `cron_runs` back into it and give
/// the merged rows the same one-time ownership migration a direct upgrade
/// gets, scoped to exactly the rows that arrived here — never re-running
/// the global pass, which would re-stamp modern rows whose NULL owner is
/// deliberate (no executing agent was known at insert).
///
/// Runs after the additive migrations, so every column the stranded table
/// shares with the schema exists on `cron_runs`; the merge list is the
/// case-insensitive intersection in canonical casing, which also keeps a
/// stranded column this schema does not know from breaking the merge.
/// Whatever prefix the interrupted attempt committed, every run row is in
/// `cron_runs`, in the working table, or (by id) in both, so INSERT OR
/// IGNORE plus dropping the working table restores a clean single-table
/// state without loss or duplication.
fn merge_stranded_cron_runs_rows(conn: &Connection) -> Result<()> {
    if !table_exists(conn, "cron_runs_no_fk")? {
        return Ok(());
    }
    // Stranded rows may reference jobs that no longer exist, and the
    // surviving cron_runs in this state is exactly the legacy FK-bearing
    // shape, so enforcement would reject the merge. The pragma is a no-op
    // inside a transaction; toggle it around one.
    conn.execute_batch("PRAGMA foreign_keys = OFF")
        .context("Failed to suspend FK enforcement for cron_runs recovery")?;
    let merged = merge_stranded_rows_locked(conn);
    let restored = conn
        .execute_batch("PRAGMA foreign_keys = ON")
        .context("Failed to restore FK enforcement after cron_runs recovery");
    let quarantined = merged?;
    restored?;
    if quarantined > 0 {
        warn_if_quarantined(conn)?;
    }
    Ok(())
}

fn merge_stranded_rows_locked(conn: &Connection) -> Result<i64> {
    fn column_names(conn: &Connection, table: &str) -> Result<Vec<String>> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let names = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(names)
    }

    let tx = begin_immediate(conn, "stranded-table merge recovery")?;
    // Re-checked under the write lock: a concurrent open may have already
    // merged and dropped the working table — a verified completion, unlike
    // contention, which fails the open.
    if !table_exists(&tx, "cron_runs_no_fk")? {
        return Ok(0);
    }
    let ours = column_names(&tx, "cron_runs")?;
    let theirs = column_names(&tx, "cron_runs_no_fk")?;
    let column_list = ours
        .iter()
        .filter(|ours_name| {
            theirs
                .iter()
                .any(|theirs_name| theirs_name.eq_ignore_ascii_case(ours_name))
        })
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    tx.execute_batch(&format!(
        "INSERT OR IGNORE INTO cron_runs ({column_list})
            SELECT {column_list} FROM cron_runs_no_fk;"
    ))
    .context("Failed to recover interrupted cron_runs rebuild state")?;
    tx.execute(
        "UPDATE cron_runs
         SET owner_agent = (SELECT j.agent_alias FROM cron_jobs j
                            WHERE j.id = cron_runs.job_id)
         WHERE owner_agent IS NULL
           AND id IN (SELECT id FROM cron_runs_no_fk)
           AND EXISTS (SELECT 1 FROM cron_jobs j
                       WHERE j.id = cron_runs.job_id
                         AND j.agent_alias IS NOT NULL
                         AND j.agent_alias != '')",
        [],
    )
    .context("Failed to stamp ownership of recovered run-history rows")?;
    let quarantined: i64 = tx
        .query_row(
            "SELECT count(*) FROM cron_runs r
             WHERE r.owner_agent IS NULL
               AND r.id IN (SELECT id FROM cron_runs_no_fk)
               AND NOT EXISTS (SELECT 1 FROM cron_jobs j WHERE j.id = r.job_id)",
            [],
            |row| row.get(0),
        )
        .context("Failed to count quarantined recovered rows")?;
    tx.execute_batch("DROP TABLE cron_runs_no_fk;")
        .context("Failed to drop the recovered cron_runs working table")?;
    tx.commit()
        .context("Failed to commit cron_runs rebuild recovery")?;
    Ok(quarantined)
}

/// One-time rebuild for legacy databases whose `cron_runs` still declares
/// `FOREIGN KEY (job_id) ... ON DELETE CASCADE`: the cascade silently erased
/// a one-shot's just-written run record when its successful completion
/// auto-deleted the job, defeating the immutable run-record contract. Run
/// history must outlive completion-time job deletion; operator-initiated
/// removals delete it explicitly instead.
///
/// Atomic: the copy/drop/rename runs as one transaction. Partial state a
/// predecessor's non-atomic attempt left behind is handled earlier in
/// `initialize_schema` by `recover_stranded_cron_runs_table` and
/// `merge_stranded_cron_runs_rows`. A table already without the foreign
/// key is left untouched.
fn drop_cron_runs_job_fk(conn: &Connection) -> Result<()> {
    let has_fk = {
        let mut stmt = conn.prepare("PRAGMA foreign_key_list(cron_runs)")?;
        let mut rows = stmt.query([])?;
        rows.next()?.is_some()
    };
    if !has_fk {
        return Ok(());
    }

    let tx = begin_immediate(conn, "foreign-key rebuild")?;
    // Re-checked under the write lock: a concurrent open may have rebuilt
    // the table while we waited for the transaction.
    let still_has_fk = {
        let mut stmt = tx.prepare("PRAGMA foreign_key_list(cron_runs)")?;
        let mut rows = stmt.query([])?;
        rows.next()?.is_some()
    };
    if !still_has_fk {
        return Ok(());
    }
    tx.execute_batch(
        "CREATE TABLE cron_runs_no_fk (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            job_id      TEXT NOT NULL,
            started_at  TEXT NOT NULL,
            finished_at TEXT NOT NULL,
            status      TEXT NOT NULL,
            output      TEXT,
            duration_ms INTEGER,
            execution   TEXT,
            delivery    TEXT,
            persistence TEXT,
            principal   TEXT,
            executing_agent TEXT,
            job_source  TEXT,
            owner_agent TEXT
        );
        INSERT INTO cron_runs_no_fk (id, job_id, started_at, finished_at, status, output,
                                     duration_ms, execution, delivery, persistence,
                                     principal, executing_agent, job_source, owner_agent)
            SELECT id, job_id, started_at, finished_at, status, output,
                   duration_ms, execution, delivery, persistence,
                   principal, executing_agent, job_source, owner_agent
            FROM cron_runs;
        DROP TABLE cron_runs;
        ALTER TABLE cron_runs_no_fk RENAME TO cron_runs;
        CREATE INDEX IF NOT EXISTS idx_cron_runs_job_id ON cron_runs(job_id);
        CREATE INDEX IF NOT EXISTS idx_cron_runs_started_at ON cron_runs(started_at);
        CREATE INDEX IF NOT EXISTS idx_cron_runs_job_started ON cron_runs(job_id, started_at);",
    )
    .context("Failed to rebuild cron_runs without the job foreign key")?;
    tx.commit()
        .context("Failed to commit cron_runs rebuild transaction")?;
    Ok(())
}

#[cfg(any(test, feature = "test-util"))]
pub fn claim_job_in_config(config: &mut Config, alias: &str, enabled: bool, ids: &[&str]) {
    config.agents.insert(
        alias.to_string(),
        zeroclaw_config::schema::AliasedAgentConfig {
            enabled,
            cron_jobs: ids.iter().map(|s| (*s).to_string()).collect(),
            ..Default::default()
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;
    use tempfile::TempDir;
    use zeroclaw_config::schema::Config;

    fn test_config(tmp: &TempDir) -> Config {
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        // Selection only offers jobs whose owner resolves, so the fixture's
        // default owner must exist as an enabled agent, as it would live.
        claim_job_in_config(&mut config, "test-agent", true, &[]);
        std::fs::create_dir_all(&config.data_dir).unwrap();
        config
    }

    #[test]
    fn chronology_baseline_historical_job_timestamps_round_trip() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_shell_job(
            &config,
            "test-agent",
            None,
            Schedule::Every { every_ms: 300_000 },
            "echo ok",
            None,
        )
        .unwrap();
        with_initialized_connection(&config, |conn| {
            conn.execute(
                "UPDATE cron_jobs SET schedule = ?1, created_at = ?2, next_run = ?3,
                 last_run = NULL WHERE id = ?4",
                params![
                    r#"{"kind":"at","at":"2025-01-02T09:15:00.123456+05:45"}"#,
                    "2025-01-01T09:15:00-03:30",
                    "2025-01-02T09:15:00.123456+05:45",
                    job.id,
                ],
            )?;
            conn.execute(
                "INSERT INTO cron_runs (job_id, started_at, finished_at, status)
                 VALUES (?1, ?2, ?3, 'ok')",
                params![
                    job.id,
                    "2025-01-01T09:00:00.001-03:30",
                    "2025-01-01T12:30:01.002Z",
                ],
            )?;
            Ok(())
        })
        .unwrap();

        let reopened = test_config(&tmp);
        let job = get_job(&reopened, &job.id).unwrap();
        assert_eq!(job.created_at.to_rfc3339(), "2025-01-01T12:45:00+00:00");
        assert_eq!(
            job.next_run.to_rfc3339(),
            "2025-01-02T03:30:00.123456+00:00"
        );
        assert_eq!(job.last_run, None);
        assert_eq!(
            serde_json::to_value(&job.schedule).unwrap(),
            serde_json::json!({"kind": "at", "at": "2025-01-02T03:30:00.123456Z"})
        );
        let round_trip: CronJob =
            serde_json::from_value(serde_json::to_value(&job).unwrap()).unwrap();
        assert_eq!(round_trip.schedule, job.schedule);
        assert_eq!(round_trip.created_at, job.created_at);
        assert_eq!(round_trip.next_run, job.next_run);
        assert_eq!(round_trip.last_run, job.last_run);
        let runs = list_runs(&reopened, &job.id, 1).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(
            runs[0].started_at.to_rfc3339(),
            "2025-01-01T12:30:00.001+00:00"
        );
        assert_eq!(
            runs[0].finished_at.to_rfc3339(),
            "2025-01-01T12:30:01.002+00:00"
        );
    }

    #[test]
    fn chronology_baseline_next_run_survives_reopening_store() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_shell_job(
            &config,
            "test-agent",
            None,
            Schedule::Every { every_ms: 300_000 },
            "echo ok",
            None,
        )
        .unwrap();
        with_initialized_connection(&config, |conn| {
            conn.execute(
                "UPDATE cron_jobs SET expression = ?1, schedule = ?2, next_run = ?3 WHERE id = ?4",
                params![
                    "30 2 * * *",
                    r#"{"kind":"cron","expr":"30 2 * * *","tz":"America/New_York"}"#,
                    "2025-03-08T07:30:00+00:00",
                    job.id,
                ],
            )?;
            Ok(())
        })
        .unwrap();
        let job = get_job(&config, &job.id).unwrap();
        let restart = "2025-03-09T06:00:00Z".parse::<DateTime<Utc>>().unwrap();
        // The startup catch-up path writes the next real wall-clock occurrence.
        skip_missed_run(&config, &job, restart).unwrap();
        drop(config);

        let reopened = test_config(&tmp);
        let persisted = get_job(&reopened, &job.id).unwrap();
        assert_eq!(persisted.next_run.to_rfc3339(), "2025-03-10T06:30:00+00:00");
        assert!(
            due_jobs(&reopened, persisted.next_run - ChronoDuration::seconds(1))
                .unwrap()
                .is_empty()
        );
        let due = due_jobs(&reopened, persisted.next_run).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, job.id);
    }

    #[test]
    fn scoped_remove_refuses_a_job_owned_by_another_agent() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "owner-agent", "*/5 * * * *", "echo ok").unwrap();

        let refused = remove_job_for_agent(&config, &job.id, "other-agent");
        assert!(refused.is_err(), "a foreign job must not be deletable");
        assert!(
            get_job(&config, &job.id).is_ok(),
            "the job must survive a refused delete"
        );

        remove_job_for_agent(&config, &job.id, "owner-agent").unwrap();
        assert!(
            get_job(&config, &job.id).is_err(),
            "the owner may delete it"
        );
    }

    #[test]
    fn scoped_remove_guarded_delete_refuses_a_stale_owner() {
        // The race the separate read cannot cover: the caller was authorized, then
        // the operator's rename cascade moved the job to another agent. Matching
        // both columns in the DELETE means the stale authorization writes nothing.
        //
        // `remove_job_for_agent` has no preliminary read, so this reaches the
        // guarded DELETE itself. It is a stale-owner write, not a deterministic
        // interleaving: the rename lands before the call rather than between a
        // successful read and the write.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "owner-agent", "*/5 * * * *", "echo ok").unwrap();

        // Stand-in for the rename landing between check and write.
        rename_jobs_by_agent(&config, "owner-agent", "new-owner").unwrap();

        let stale = remove_job_for_agent(&config, &job.id, "owner-agent");
        assert!(
            stale.is_err(),
            "an authorization from before the rename must not delete the job"
        );
        assert_eq!(
            get_job(&config, &job.id).unwrap().agent_alias,
            "new-owner",
            "the job must remain with its new owner"
        );
    }

    #[test]
    fn scoped_update_read_check_refuses_a_stale_owner() {
        // This one stops at `update_job_for_agent`'s preliminary ownership read,
        // so it never reaches the guarded UPDATE. The test below covers that
        // statement directly.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "owner-agent", "*/5 * * * *", "echo ok").unwrap();
        assert!(job.enabled);

        rename_jobs_by_agent(&config, "owner-agent", "new-owner").unwrap();

        let stale = update_job_for_agent(
            &config,
            &job.id,
            "owner-agent",
            CronJobPatch {
                enabled: Some(false),
                ..CronJobPatch::default()
            },
        );
        assert!(
            stale.is_err(),
            "an authorization from before the rename must not patch the job"
        );
        assert!(
            get_job(&config, &job.id).unwrap().enabled,
            "the job's state must be untouched by the refused patch"
        );
    }

    #[test]
    fn scoped_update_guarded_write_refuses_a_stale_owner() {
        // Calls `update_job_inner` directly with the stale owner, which is what
        // the guarded UPDATE sees once the preliminary read is out of the way.
        // Without the `agent_alias` term in the WHERE clause this patch lands.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "owner-agent", "*/5 * * * *", "echo ok").unwrap();
        assert!(job.enabled);

        rename_jobs_by_agent(&config, "owner-agent", "new-owner").unwrap();

        let stale = update_job_inner(
            &config,
            &job.id,
            Some("owner-agent"),
            CronJobPatch {
                enabled: Some(false),
                ..CronJobPatch::default()
            },
        );
        assert!(
            stale.is_err(),
            "the guarded UPDATE must match no row for the former owner"
        );

        let after = get_job(&config, &job.id).unwrap();
        assert!(after.enabled, "the refused patch must not change the job");
        assert_eq!(
            after.agent_alias, "new-owner",
            "the job must remain with its new owner"
        );
    }

    #[test]
    fn scoped_update_still_works_for_the_owner() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "owner-agent", "*/5 * * * *", "echo ok").unwrap();

        let updated = update_job_for_agent(
            &config,
            &job.id,
            "owner-agent",
            CronJobPatch {
                enabled: Some(false),
                ..CronJobPatch::default()
            },
        )
        .unwrap();
        assert!(!updated.enabled);
        assert!(!get_job(&config, &job.id).unwrap().enabled);
    }

    #[test]
    fn unscoped_helpers_still_serve_operator_callers() {
        // The gateway and scheduler call these with no agent in hand; scoping the
        // agent-facing paths must not take that away.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "owner-agent", "*/5 * * * *", "echo ok").unwrap();

        update_job(
            &config,
            &job.id,
            CronJobPatch {
                enabled: Some(false),
                ..CronJobPatch::default()
            },
        )
        .unwrap();
        assert!(!get_job(&config, &job.id).unwrap().enabled);
        remove_job(&config, &job.id).unwrap();
        assert!(get_job(&config, &job.id).is_err());
    }

    fn cron_dir(config: &Config) -> std::path::PathBuf {
        config.data_dir.join("cron")
    }

    fn cron_db(config: &Config) -> std::path::PathBuf {
        cron_dir(config).join("jobs.db")
    }

    async fn recv_log_event(
        rx: &mut tokio::sync::broadcast::Receiver<serde_json::Value>,
        message: &str,
        job_id: &str,
    ) -> serde_json::Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let step = remaining.min(std::time::Duration::from_millis(50));
            match tokio::time::timeout(step, rx.recv()).await {
                Ok(Ok(value))
                    if value
                        .get("message")
                        .and_then(|v| v.as_str())
                        .is_some_and(|candidate| candidate == message)
                        && value
                            .get("attributes")
                            .and_then(|a| a.get("job_id"))
                            .and_then(|v| v.as_str())
                            .is_some_and(|id| id == job_id) =>
                {
                    return value;
                }
                Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
                Err(_elapsed) => {}
            }
        }
        panic!("did not find log event: {message} for job {job_id}");
    }

    #[test]
    fn read_only_queries_on_empty_workspace_do_not_initialize_cron_db() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        assert!(list_jobs(&config).unwrap().is_empty());
        assert!(due_jobs(&config, Utc::now()).unwrap().is_empty());
        assert!(all_overdue_jobs(&config, Utc::now()).unwrap().is_empty());
        assert!(list_runs(&config, "missing", 10).unwrap().is_empty());

        let err = get_job(&config, "missing").unwrap_err();
        assert!(err.to_string().contains("not found"));

        assert!(
            !cron_dir(&config).exists(),
            "read-only queries should not create the cron directory"
        );
        assert!(
            !cron_db(&config).exists(),
            "read-only queries should not create jobs.db"
        );
    }

    #[test]
    fn first_write_initializes_schema_and_follow_up_reads_work() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let job = add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();

        assert!(cron_db(&config).exists());
        assert_eq!(get_job(&config, &job.id).unwrap().id, job.id);
        assert_eq!(list_jobs(&config).unwrap().len(), 1);
    }

    /// Force a job's `next_run` into the past so it is selected by `due_jobs`
    /// without waiting for its real schedule.
    fn force_due(config: &Config, job_id: &str) {
        let past = (Utc::now() - ChronoDuration::hours(1)).to_rfc3339();
        with_initialized_connection(config, |conn| {
            conn.execute(
                "UPDATE cron_jobs SET next_run = ?1 WHERE id = ?2",
                params![past, job_id],
            )?;
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn claim_job_is_atomic_and_blocks_second_claim() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();
        let now = Utc::now();

        assert!(
            claim_job(&config, &job.id, now).unwrap(),
            "first claim should win"
        );
        assert!(
            !claim_job(&config, &job.id, now).unwrap(),
            "second claim must fail while the job is locked"
        );

        release_job(&config, &job.id).unwrap();
        assert!(
            claim_job(&config, &job.id, now).unwrap(),
            "claim should win again after release"
        );
    }

    #[test]
    fn agent_claim_rechecks_owner_at_the_claim_boundary() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "owner-agent", "*/5 * * * *", "echo ok").unwrap();

        // Simulate a successful scoped authorization followed by the operator's
        // rename before the effect. The guarded UPDATE must reject the stale owner.
        assert_eq!(
            get_job_for_agent(&config, &job.id, "owner-agent")
                .unwrap()
                .agent_alias,
            "owner-agent"
        );
        rename_jobs_by_agent(&config, "owner-agent", "new-owner").unwrap();

        let now = Utc::now();
        assert!(!claim_job_for_agent(&config, &job.id, "owner-agent", now).unwrap());
        assert!(claim_job_for_agent(&config, &job.id, "new-owner", now).unwrap());
        assert!(!claim_job_for_agent(&config, &job.id, "new-owner", now).unwrap());
        release_job(&config, &job.id).unwrap();
    }

    #[test]
    fn agent_claim_token_prevents_late_release_from_clearing_replacement() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "owner-agent", "*/5 * * * *", "echo ok").unwrap();
        let now = Utc::now();

        let first = claim_job_for_agent_with_token(&config, &job.id, "owner-agent", now)
            .unwrap()
            .expect("first claim should win");
        release_job_for_token(&config, &job.id, &first).unwrap();

        let second = claim_job_for_agent_with_token(&config, &job.id, "owner-agent", now)
            .unwrap()
            .expect("replacement claim should win");
        assert!(!release_job_for_token(&config, &job.id, &first).unwrap());
        assert!(due_jobs(&config, now).unwrap().is_empty());
        assert!(release_job_for_token(&config, &job.id, &second).unwrap());
    }

    #[test]
    fn clear_stale_locks_preserves_current_process_agent_claim() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "owner-agent", "*/5 * * * *", "echo ok").unwrap();
        let now = Utc::now();

        let token = claim_job_for_agent_with_token(&config, &job.id, "owner-agent", now)
            .unwrap()
            .expect("agent claim should win");
        assert_eq!(clear_stale_locks(&config).unwrap(), 0);
        assert!(due_jobs(&config, now).unwrap().is_empty());
        assert!(release_job_for_token(&config, &job.id, &token).unwrap());
    }

    #[test]
    fn scheduled_token_survives_recovery_and_fences_stale_release() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();
        let first = claim_scheduled_job_with_token(&config, &job.id, Utc::now())
            .unwrap()
            .unwrap();
        assert!(
            claim_scheduled_job_with_token(&config, &job.id, Utc::now())
                .unwrap()
                .is_none()
        );
        assert_eq!(clear_stale_locks(&config).unwrap(), 0);
        assert!(release_job_for_token(&config, &job.id, &first).unwrap());
        let second = claim_scheduled_job_with_token(&config, &job.id, Utc::now())
            .unwrap()
            .unwrap();
        assert!(!release_job_for_token(&config, &job.id, &first).unwrap());
        assert_eq!(clear_stale_locks(&config).unwrap(), 0);
        assert!(release_job_for_token(&config, &job.id, &second).unwrap());
    }

    #[test]
    fn scheduled_claim_recovers_after_owner_process_exit() {
        const CHILD: &str = "ZEROCLAW_TEST_CRON_CLAIM_CHILD";
        const JOB: &str = "ZEROCLAW_TEST_CRON_CLAIM_JOB";
        if let Some(dir) = std::env::var_os(CHILD) {
            let config = Config {
                data_dir: std::path::PathBuf::from(dir),
                ..Config::default()
            };
            let id = std::env::var(JOB).unwrap();
            let token = claim_scheduled_job_with_token(&config, &id, Utc::now())
                .unwrap()
                .expect("child must claim the scheduled job");
            assert_eq!(clear_stale_locks(&config).unwrap(), 0);
            // The claim's process-local registration vanishes when this child
            // exits; no in-process cleanup runs for this deliberately raw token.
            assert!(!token.is_empty());
            return;
        }

        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "store::tests::scheduled_claim_recovers_after_owner_process_exit",
                "--nocapture",
            ])
            .env(CHILD, &config.data_dir)
            .env(JOB, &job.id)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "child test was not executed"
        );
        assert!(
            claim_scheduled_job_with_token(&config, &job.id, Utc::now())
                .unwrap()
                .is_none()
        );
        assert_eq!(clear_stale_locks(&config).unwrap(), 1);
        let recovered = claim_scheduled_job_with_token(&config, &job.id, Utc::now())
            .unwrap()
            .expect("new process can claim after recovery");
        assert!(release_job_for_token(&config, &job.id, &recovered).unwrap());
    }

    #[test]
    fn clear_stale_locks_serializes_new_agent_claims() {
        let tmp = TempDir::new().unwrap();
        let config = std::sync::Arc::new(test_config(&tmp));
        let job = add_job(&config, "owner-agent", "*/5 * * * *", "echo ok").unwrap();
        let now = Utc::now();

        // A legacy/scheduled claim has no token and is eligible for startup
        // recovery. The concurrent agent claim must not be able to register
        // and write its replacement while recovery is between its snapshot and
        // cleanup UPDATE.
        assert!(claim_job(&config, &job.id, now).unwrap());

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel();
        let claim_config = config.clone();
        let claim_job_id = job.id.clone();
        let claim_thread = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            go_rx.recv().unwrap();
            claim_job_for_agent_with_token(&claim_config, &claim_job_id, "owner-agent", Utc::now())
        });

        let cleared = clear_stale_locks_inner(&config, || {
            started_rx.recv().unwrap();
            go_tx.send(()).unwrap();

            // `claim_job_for_agent_with_token` has been released to run, but
            // its registration must wait for recovery's registry guard.
            assert!(LIVE_AGENT_CLAIM_TOKENS.try_lock().is_err());
        })
        .unwrap();
        assert_eq!(cleared, 1, "the pre-existing stale claim should be cleared");

        let token = claim_thread
            .join()
            .unwrap()
            .unwrap()
            .expect("the new claim should win after recovery");
        assert!(
            !claim_job_for_agent(&config, &job.id, "owner-agent", Utc::now()).unwrap(),
            "a second execution must remain blocked by the admitted claim"
        );
        assert!(release_job_for_token(&config, &job.id, &token).unwrap());
    }

    #[test]
    fn agent_run_history_rechecks_owner_in_the_history_query() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "owner-agent", "*/5 * * * *", "echo ok").unwrap();
        let now = Utc::now();
        record_run(
            &config,
            &job.id,
            now,
            now,
            "ok",
            RunOutcomes {
                execution: "ok",
                delivery: "not_required",
                persistence: "not_bound",
            },
            RunProvenance {
                principal: None,
                executing_agent: Some("owner-agent"),
                job_source: Some("imperative"),
            },
            Some("private output"),
            0,
        )
        .unwrap();

        assert_eq!(
            list_runs_for_agent(&config, &job.id, "owner-agent", 10)
                .unwrap()
                .len(),
            1
        );
        rename_jobs_by_agent(&config, "owner-agent", "new-owner").unwrap();

        assert!(
            list_runs_for_agent(&config, &job.id, "owner-agent", 10)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            list_runs_for_agent(&config, &job.id, "new-owner", 10)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn due_jobs_skips_claimed_jobs() {
        // a job that is in flight must not be selected
        // again by the scheduler while its previous run is still running.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();
        force_due(&config, &job.id);
        let now = Utc::now();

        assert_eq!(
            due_jobs(&config, now).unwrap().len(),
            1,
            "job is due before being claimed"
        );
        assert_eq!(all_overdue_jobs(&config, now).unwrap().len(), 1);

        assert!(claim_job(&config, &job.id, now).unwrap());

        assert!(
            due_jobs(&config, now).unwrap().is_empty(),
            "a claimed (in-flight) job must not be re-selected by due_jobs"
        );
        assert!(
            all_overdue_jobs(&config, now).unwrap().is_empty(),
            "a claimed (in-flight) job must not be re-selected by the catch-up path"
        );

        release_job(&config, &job.id).unwrap();
        assert_eq!(
            due_jobs(&config, now).unwrap().len(),
            1,
            "after release the job is due again until it is rescheduled"
        );
    }

    #[test]
    fn clear_stale_locks_releases_in_flight_locks() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();
        force_due(&config, &job.id);
        let now = Utc::now();

        assert!(claim_job(&config, &job.id, now).unwrap());
        assert!(due_jobs(&config, now).unwrap().is_empty());

        assert_eq!(
            clear_stale_locks(&config).unwrap(),
            1,
            "the one in-flight lock should be cleared"
        );
        assert_eq!(
            due_jobs(&config, now).unwrap().len(),
            1,
            "after clearing the stale lock the job is eligible again"
        );
        assert_eq!(
            clear_stale_locks(&config).unwrap(),
            0,
            "clearing again when idle releases nothing"
        );
    }

    #[test]
    fn clear_stale_locks_on_empty_workspace_does_not_create_db() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        assert_eq!(clear_stale_locks(&config).unwrap(), 0);
        assert!(
            !cron_db(&config).exists(),
            "clear_stale_locks must not create the cron DB on an empty workspace"
        );
    }

    #[test]
    fn empty_declarative_sync_on_empty_workspace_does_not_initialize_cron_db() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        sync_declarative_jobs(&config, &std::collections::HashMap::new()).unwrap();

        assert!(
            !cron_dir(&config).exists(),
            "empty declarative sync should not create the cron directory"
        );
        assert!(
            !cron_db(&config).exists(),
            "empty declarative sync should not create jobs.db"
        );
    }

    #[test]
    fn read_existing_old_schema_db_migrates_before_querying_new_columns() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let cron_dir = cron_dir(&config);
        std::fs::create_dir_all(&cron_dir).unwrap();
        let db_path = cron_db(&config);
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE cron_jobs (
                id               TEXT PRIMARY KEY,
                expression       TEXT NOT NULL,
                command          TEXT NOT NULL,
                schedule         TEXT,
                job_type         TEXT NOT NULL DEFAULT 'shell',
                prompt           TEXT,
                name             TEXT,
                session_target   TEXT NOT NULL DEFAULT 'isolated',
                model            TEXT,
                enabled          INTEGER NOT NULL DEFAULT 1,
                delivery         TEXT,
                delete_after_run INTEGER NOT NULL DEFAULT 0,
                allowed_tools    TEXT,
                created_at       TEXT NOT NULL,
                next_run         TEXT NOT NULL,
                last_run         TEXT,
                last_status      TEXT,
                last_output      TEXT
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cron_jobs (
                id, expression, command, schedule, job_type, session_target,
                enabled, delete_after_run, created_at, next_run
             ) VALUES (?1, ?2, ?3, ?4, 'shell', 'isolated', 1, 0, ?5, ?6)",
            params![
                "legacy-schema",
                "*/5 * * * *",
                "echo legacy",
                Option::<String>::None,
                Utc::now().to_rfc3339(),
                (Utc::now() + ChronoDuration::minutes(5)).to_rfc3339(),
            ],
        )
        .unwrap();
        drop(conn);

        let jobs = list_jobs(&config).unwrap();

        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, "legacy-schema");
        assert_eq!(jobs[0].source, "imperative");
        assert!(jobs[0].uses_memory);

        let conn = Connection::open(&db_path).unwrap();
        let columns: Vec<String> = conn
            .prepare("PRAGMA table_info(cron_jobs)")
            .unwrap()
            .query_map([], |row| row.get(1))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(columns.iter().any(|name| name == "source"));
        assert!(columns.iter().any(|name| name == "uses_memory"));
    }

    #[test]
    fn legacy_cron_runs_schema_gains_outcome_columns() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let cron_dir = cron_dir(&config);
        std::fs::create_dir_all(&cron_dir).unwrap();
        let db_path = cron_db(&config);
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE cron_jobs (
                id               TEXT PRIMARY KEY,
                expression       TEXT NOT NULL,
                command          TEXT NOT NULL,
                created_at       TEXT NOT NULL,
                next_run         TEXT NOT NULL
            );
            CREATE TABLE cron_runs (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id      TEXT NOT NULL,
                started_at  TEXT NOT NULL,
                finished_at TEXT NOT NULL,
                status      TEXT NOT NULL,
                output      TEXT,
                duration_ms INTEGER,
                FOREIGN KEY (job_id) REFERENCES cron_jobs(id) ON DELETE CASCADE
            );",
        )
        .unwrap();
        let now = Utc::now();
        conn.execute(
            "INSERT INTO cron_jobs (id, expression, command, created_at, next_run)
             VALUES ('legacy-runs', '*/5 * * * *', 'echo legacy', ?1, ?2)",
            params![
                now.to_rfc3339(),
                (now + ChronoDuration::minutes(5)).to_rfc3339(),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cron_runs (job_id, started_at, finished_at, status, output, duration_ms)
             VALUES ('legacy-runs', ?1, ?2, 'ok', 'done', 5)",
            params![
                now.to_rfc3339(),
                (now + ChronoDuration::milliseconds(5)).to_rfc3339(),
            ],
        )
        .unwrap();
        drop(conn);

        // Reading through the public API migrates first; the pre-migration
        // row reads back with the triple absent, not defaulted.
        let runs = list_runs(&config, "legacy-runs", 10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "ok");
        assert!(runs[0].execution.is_none());
        assert!(runs[0].delivery.is_none());
        assert!(runs[0].persistence.is_none());

        // A run recorded after migration carries all three axes.
        record_run(
            &config,
            "legacy-runs",
            now + ChronoDuration::seconds(1),
            now + ChronoDuration::seconds(2),
            "ok",
            RunOutcomes {
                execution: "ok",
                delivery: "delivered",
                persistence: "not_bound",
            },
            RunProvenance {
                principal: None,
                executing_agent: None,
                job_source: None,
            },
            Some("done"),
            1000,
        )
        .unwrap();
        let runs = list_runs(&config, "legacy-runs", 10).unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].execution.as_deref(), Some("ok"));
        assert_eq!(runs[0].delivery.as_deref(), Some("delivered"));
        assert_eq!(runs[0].persistence.as_deref(), Some("not_bound"));

        let conn = Connection::open(&db_path).unwrap();
        let columns: Vec<String> = conn
            .prepare("PRAGMA table_info(cron_runs)")
            .unwrap()
            .query_map([], |row| row.get(1))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for name in ["execution", "delivery", "persistence"] {
            assert!(columns.iter().any(|c| c == name), "missing {name}");
        }
    }

    #[test]
    fn legacy_fk_cron_runs_rebuild_preserves_rows_and_drops_cascade() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let cron_dir = cron_dir(&config);
        std::fs::create_dir_all(&cron_dir).unwrap();
        let db_path = cron_db(&config);
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE cron_jobs (
                id               TEXT PRIMARY KEY,
                expression       TEXT NOT NULL,
                command          TEXT NOT NULL,
                created_at       TEXT NOT NULL,
                next_run         TEXT NOT NULL
            );
            CREATE TABLE cron_runs (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id      TEXT NOT NULL,
                started_at  TEXT NOT NULL,
                finished_at TEXT NOT NULL,
                status      TEXT NOT NULL,
                output      TEXT,
                duration_ms INTEGER,
                FOREIGN KEY (job_id) REFERENCES cron_jobs(id) ON DELETE CASCADE
            );",
        )
        .unwrap();
        let now = Utc::now();
        conn.execute(
            "INSERT INTO cron_jobs (id, expression, command, created_at, next_run)
             VALUES ('legacy-fk', '*/5 * * * *', 'echo legacy', ?1, ?2)",
            params![
                now.to_rfc3339(),
                (now + ChronoDuration::minutes(5)).to_rfc3339(),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cron_runs (job_id, started_at, finished_at, status, output, duration_ms)
             VALUES ('legacy-fk', ?1, ?2, 'ok', 'done', 5)",
            params![
                now.to_rfc3339(),
                (now + ChronoDuration::milliseconds(5)).to_rfc3339(),
            ],
        )
        .unwrap();
        drop(conn);

        // Opening through the public API rebuilds the table: the row
        // survives the rebuild and the cascade is gone.
        let runs = list_runs(&config, "legacy-fk", 10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "ok");

        let conn = Connection::open(&db_path).unwrap();
        let fk_count: i64 = conn
            .prepare("SELECT count(*) FROM pragma_foreign_key_list('cron_runs')")
            .unwrap()
            .query_row([], |row| row.get(0))
            .unwrap();
        assert_eq!(fk_count, 0, "rebuild must drop the job foreign key");
        // Deleting the job no longer erases the history.
        conn.execute("PRAGMA foreign_keys = ON", []).unwrap();
        conn.execute("DELETE FROM cron_jobs WHERE id = 'legacy-fk'", [])
            .unwrap();
        drop(conn);
        let runs = list_runs(&config, "legacy-fk", 10).unwrap();
        assert_eq!(runs.len(), 1, "run history must outlive the job row");
    }

    fn legacy_fk_cron_runs_schema(conn: &Connection) {
        conn.execute_batch(
            "CREATE TABLE cron_runs (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id      TEXT NOT NULL,
                started_at  TEXT NOT NULL,
                finished_at TEXT NOT NULL,
                status      TEXT NOT NULL,
                output      TEXT,
                duration_ms INTEGER,
                FOREIGN KEY (job_id) REFERENCES cron_jobs(id) ON DELETE CASCADE
            );",
        )
        .unwrap();
    }

    fn insert_legacy_run_with_id(conn: &Connection, table: &str, job_id: &str, id: i64) {
        let now = Utc::now();
        conn.execute(
            &format!(
                "INSERT INTO {table} (id, job_id, started_at, finished_at, status, output, duration_ms)
                 VALUES ({id}, ?1, ?2, ?3, 'ok', 'done', 5)"
            ),
            params![
                job_id,
                now.to_rfc3339(),
                (now + ChronoDuration::milliseconds(5)).to_rfc3339(),
            ],
        )
        .unwrap();
    }

    #[test]
    fn interrupted_fk_rebuild_recovers_without_data_loss() {
        // State A: an earlier attempt was interrupted after copying into the
        // working table but before dropping the original — both tables
        // exist, the original still carries the foreign key and the row.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        std::fs::create_dir_all(cron_dir(&config)).unwrap();
        let conn = Connection::open(cron_db(&config)).unwrap();
        conn.execute_batch(
            "CREATE TABLE cron_jobs (
                id               TEXT PRIMARY KEY,
                expression       TEXT NOT NULL,
                command          TEXT NOT NULL,
                created_at       TEXT NOT NULL,
                next_run         TEXT NOT NULL
            );
            INSERT INTO cron_jobs (id, expression, command, created_at, next_run)
            VALUES ('interrupted-a', '* * * * *', 'echo a', '2026-01-01T00:00:00Z',
                    '2026-01-01T00:05:00Z');",
        )
        .unwrap();
        legacy_fk_cron_runs_schema(&conn);
        insert_legacy_run_with_id(&conn, "cron_runs", "interrupted-a", 1);
        conn.execute_batch(
            "CREATE TABLE cron_runs_no_fk (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id      TEXT NOT NULL,
                started_at  TEXT NOT NULL,
                finished_at TEXT NOT NULL,
                status      TEXT NOT NULL,
                output      TEXT,
                duration_ms INTEGER,
                execution   TEXT,
                delivery    TEXT,
                persistence TEXT,
                principal   TEXT,
                executing_agent TEXT,
                job_source  TEXT
            );",
        )
        .unwrap();
        insert_legacy_run_with_id(&conn, "cron_runs_no_fk", "interrupted-a", 1);
        // A stranded row whose job is gone: the surviving cron_runs still
        // declares the FK, so the merge must run with enforcement off or
        // this row is lost.
        insert_legacy_run_with_id(&conn, "cron_runs_no_fk", "gone-job", 2);
        drop(conn);

        let runs = list_runs(&config, "interrupted-a", 10).unwrap();
        assert_eq!(runs.len(), 1, "row must survive exactly once, {runs:?}");
        assert_eq!(
            list_runs(&config, "gone-job", 10).unwrap().len(),
            1,
            "an orphan stranded row must merge despite the legacy FK"
        );

        let conn = Connection::open(cron_db(&config)).unwrap();
        let temp_gone: i64 = conn
            .prepare(
                "SELECT count(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'cron_runs_no_fk'",
            )
            .unwrap()
            .query_row([], |row| row.get(0))
            .unwrap();
        assert_eq!(temp_gone, 0);
        let fk_count: i64 = conn
            .prepare("SELECT count(*) FROM pragma_foreign_key_list('cron_runs')")
            .unwrap()
            .query_row([], |row| row.get(0))
            .unwrap();
        assert_eq!(fk_count, 0);
        drop(conn);

        // State B: interrupted after the drop; a later startup recreated a
        // fresh empty `cron_runs` while the history sat stranded in the
        // working table.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        std::fs::create_dir_all(cron_dir(&config)).unwrap();
        let conn = Connection::open(cron_db(&config)).unwrap();
        conn.execute_batch(
            "CREATE TABLE cron_jobs (
                id               TEXT PRIMARY KEY,
                expression       TEXT NOT NULL,
                command          TEXT NOT NULL,
                created_at       TEXT NOT NULL,
                next_run         TEXT NOT NULL
            );
            CREATE TABLE cron_runs (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id      TEXT NOT NULL,
                started_at  TEXT NOT NULL,
                finished_at TEXT NOT NULL,
                status      TEXT NOT NULL,
                output      TEXT,
                duration_ms INTEGER
            );
            CREATE TABLE cron_runs_no_fk (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id      TEXT NOT NULL,
                started_at  TEXT NOT NULL,
                finished_at TEXT NOT NULL,
                status      TEXT NOT NULL,
                output      TEXT,
                duration_ms INTEGER,
                execution   TEXT,
                delivery    TEXT,
                persistence TEXT,
                principal   TEXT,
                executing_agent TEXT,
                job_source  TEXT
            );",
        )
        .unwrap();
        insert_legacy_run_with_id(&conn, "cron_runs_no_fk", "interrupted-b", 1);
        drop(conn);

        let runs = list_runs(&config, "interrupted-b", 10).unwrap();
        assert_eq!(runs.len(), 1, "stranded history must be recovered");
    }

    #[test]
    fn manual_persist_fails_after_concurrent_job_removal() {
        // An operator's remove_job completes while a manual run is still
        // executing: the completion must fail and roll back rather than
        // resurrect an orphan row the operator explicitly purged.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();
        remove_job(&config, &job.id).unwrap();

        let now = Utc::now();
        let err = persist_manual_run_result(
            &config,
            &job,
            now,
            now + ChronoDuration::milliseconds(5),
            "ok",
            RunOutcomes {
                execution: "ok",
                delivery: "not_required",
                persistence: "not_bound",
            },
            RunProvenance {
                principal: None,
                executing_agent: Some("test-agent"),
                job_source: Some("imperative"),
            },
            Some("late"),
            5,
        )
        .expect_err("persist must fail once the job is removed");
        assert!(err.to_string().contains("was removed"), "{err}");
        assert!(list_runs(&config, &job.id, 10).unwrap().is_empty());
    }

    #[test]
    fn agent_removal_purges_retained_one_shot_history() {
        // A retained one-shot record (its job already auto-deleted) is
        // owned by its stamped executor: deleting that agent's cron state
        // must find and purge it even with no live job row to walk.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let now = Utc::now();
        record_run(
            &config,
            "gone-one-shot",
            now,
            now + ChronoDuration::milliseconds(5),
            "ok",
            RunOutcomes {
                execution: "ok",
                delivery: "not_required",
                persistence: "not_bound",
            },
            RunProvenance {
                principal: None,
                executing_agent: Some("retired-agent"),
                job_source: Some("imperative"),
            },
            Some("done"),
            5,
        )
        .unwrap();
        assert_eq!(list_runs(&config, "gone-one-shot", 10).unwrap().len(), 1);

        remove_jobs_by_agent(&config, "retired-agent").unwrap();
        assert!(list_runs(&config, "gone-one-shot", 10).unwrap().is_empty());
    }

    #[test]
    fn declarative_sync_purges_retained_history_of_removed_declarations() {
        // A completed declarative At one-shot leaves only its retained run
        // row behind; removing the declaration from config must purge it
        // through the row's own job_source stamp.
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["still-declared"]);
        let now = Utc::now();
        record_run(
            &config,
            "completed-decl-one-shot",
            now,
            now + ChronoDuration::milliseconds(5),
            "ok",
            RunOutcomes {
                execution: "ok",
                delivery: "not_required",
                persistence: "not_bound",
            },
            RunProvenance {
                principal: None,
                executing_agent: Some("test-agent"),
                job_source: Some("declarative"),
            },
            Some("done"),
            5,
        )
        .unwrap();

        // Reconcile with a config that still declares a DIFFERENT job but
        // no longer declares the completed one.
        let decls = decls_map(vec![make_shell_decl(
            "still-declared",
            "0 2 * * *",
            "echo backup",
        )]);
        sync_declarative_jobs(&config, &decls).unwrap();

        assert!(
            list_runs(&config, "completed-decl-one-shot", 10)
                .unwrap()
                .is_empty(),
            "retained declarative history must be purged with its declaration"
        );
        // The still-declared job's state is untouched.
        assert!(get_job(&config, "still-declared").is_ok());
    }

    #[test]
    fn predecessor_stranded_table_without_new_columns_recovers() {
        // The actual predecessor migration's working table predates the
        // later additive columns; recovery must merge by the columns the
        // stranded table really has, not the current full set.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        std::fs::create_dir_all(cron_dir(&config)).unwrap();
        let conn = Connection::open(cron_db(&config)).unwrap();
        conn.execute_batch(
            "CREATE TABLE cron_jobs (
                id               TEXT PRIMARY KEY,
                expression       TEXT NOT NULL,
                command          TEXT NOT NULL,
                created_at       TEXT NOT NULL,
                next_run         TEXT NOT NULL
            );
            CREATE TABLE cron_runs (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id      TEXT NOT NULL,
                started_at  TEXT NOT NULL,
                finished_at TEXT NOT NULL,
                status      TEXT NOT NULL,
                output      TEXT,
                duration_ms INTEGER
            );
            CREATE TABLE cron_runs_no_fk (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id      TEXT NOT NULL,
                started_at  TEXT NOT NULL,
                finished_at TEXT NOT NULL,
                status      TEXT NOT NULL,
                output      TEXT,
                duration_ms INTEGER,
                execution   TEXT,
                delivery    TEXT,
                persistence TEXT,
                principal   TEXT,
                executing_agent TEXT
            );",
        )
        .unwrap();
        insert_legacy_run_with_id(&conn, "cron_runs_no_fk", "predecessor-strand", 1);
        drop(conn);

        // Recovery through the public open path must preserve the row even
        // though the stranded table lacks job_source and owner_agent.
        let runs = list_runs(&config, "predecessor-strand", 10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "ok");
        assert!(runs[0].job_source.is_none());
        assert!(runs[0].owner_agent.is_none());

        // A subsequent open finds a clean single-table state.
        let runs = list_runs(&config, "predecessor-strand", 10).unwrap();
        assert_eq!(runs.len(), 1);
    }

    #[test]
    fn owner_scoped_read_carries_ownership_through_rename() {
        // The ownership predicate rides the read itself, so a rename or
        // owner re-point between any prior check and the read changes what
        // the read returns: the former owner receives neither output nor
        // provenance, on the live and the retained path alike.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let now = Utc::now();

        // Live path: owned job with a run row.
        let job = add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();
        record_run(
            &config,
            &job.id,
            now,
            now + ChronoDuration::milliseconds(5),
            "ok",
            RunOutcomes {
                execution: "ok",
                delivery: "not_required",
                persistence: "not_bound",
            },
            RunProvenance {
                principal: None,
                executing_agent: Some("test-agent"),
                job_source: Some("imperative"),
            },
            Some("live-secret"),
            5,
        )
        .unwrap();
        assert_eq!(
            list_runs_for_agent(&config, &job.id, "test-agent", 10)
                .unwrap()
                .len(),
            1
        );
        rename_jobs_by_agent(&config, "test-agent", "agent-b").unwrap();
        assert!(
            list_runs_for_agent(&config, &job.id, "test-agent", 10)
                .unwrap()
                .is_empty(),
            "the former owner must receive nothing after the rename"
        );
        assert_eq!(
            list_runs_for_agent(&config, &job.id, "agent-b", 10)
                .unwrap()
                .len(),
            1
        );

        // Retained path: a one-shot record with no live job.
        record_run(
            &config,
            "retained-scoped",
            now,
            now + ChronoDuration::milliseconds(5),
            "ok",
            RunOutcomes {
                execution: "ok",
                delivery: "not_required",
                persistence: "not_bound",
            },
            RunProvenance {
                principal: None,
                executing_agent: Some("agent-c"),
                job_source: Some("imperative"),
            },
            Some("retained-secret"),
            5,
        )
        .unwrap();
        assert_eq!(
            list_runs_for_agent(&config, "retained-scoped", "agent-c", 10)
                .unwrap()
                .len(),
            1
        );
        rename_jobs_by_agent(&config, "agent-c", "agent-d").unwrap();
        assert!(
            list_runs_for_agent(&config, "retained-scoped", "agent-c", 10)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            list_runs_for_agent(&config, "retained-scoped", "agent-d", 10)
                .unwrap()
                .len(),
            1
        );

        // Legacy rows without an owner resolve through the LIVE job's
        // current owner only.
        let legacy_job = add_job(&config, "test-agent", "*/5 * * * *", "echo legacy").unwrap();
        record_run(
            &config,
            &legacy_job.id,
            now,
            now + ChronoDuration::milliseconds(5),
            "ok",
            RunOutcomes {
                execution: "ok",
                delivery: "not_required",
                persistence: "not_bound",
            },
            RunProvenance {
                principal: None,
                executing_agent: None,
                job_source: Some("imperative"),
            },
            Some("legacy-row"),
            5,
        )
        .unwrap();
        assert_eq!(
            list_runs_for_agent(&config, &legacy_job.id, "test-agent", 10)
                .unwrap()
                .len(),
            1
        );
        assert!(
            list_runs_for_agent(&config, &legacy_job.id, "someone-else", 10)
                .unwrap()
                .is_empty()
        );
    }

    /// Predecessor-shaped fixture: cron_runs carries the provenance columns
    /// but not yet `owner_agent`.
    fn pre_owner_schema(conn: &Connection) {
        conn.execute_batch(
            "CREATE TABLE cron_jobs (
                id               TEXT PRIMARY KEY,
                expression       TEXT NOT NULL,
                command          TEXT NOT NULL,
                created_at       TEXT NOT NULL,
                next_run         TEXT NOT NULL,
                last_run         TEXT,
                last_status      TEXT,
                last_output      TEXT,
                agent_alias      TEXT NOT NULL DEFAULT ''
            );
            CREATE TABLE cron_runs (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id      TEXT NOT NULL,
                started_at  TEXT NOT NULL,
                finished_at TEXT NOT NULL,
                status      TEXT NOT NULL,
                output      TEXT,
                duration_ms INTEGER,
                execution   TEXT,
                delivery    TEXT,
                persistence TEXT,
                principal   TEXT,
                executing_agent TEXT,
                job_source  TEXT
            );",
        )
        .unwrap();
    }

    fn insert_pre_owner_run(conn: &Connection, job_id: &str, executor: &str, output: &str) {
        let now = Utc::now();
        conn.execute(
            "INSERT INTO cron_runs (job_id, started_at, finished_at, status, output,
                                    duration_ms, execution, delivery, persistence,
                                    executing_agent, job_source)
             VALUES (?1, ?2, ?3, 'ok', ?4, 5,
                     'ok', 'not_required', 'not_bound', ?5, 'imperative')",
            params![
                job_id,
                now.to_rfc3339(),
                (now + ChronoDuration::milliseconds(5)).to_rfc3339(),
                output,
                executor,
            ],
        )
        .unwrap();
    }

    fn insert_pre_owner_job(conn: &Connection, id: &str, alias: &str) {
        let now = Utc::now();
        conn.execute(
            "INSERT INTO cron_jobs (id, expression, command, created_at, next_run, agent_alias)
             VALUES (?1, '*/5 * * * *', 'echo live', ?2, ?3, ?4)",
            params![
                id,
                now.to_rfc3339(),
                (now + ChronoDuration::minutes(5)).to_rfc3339(),
                alias,
            ],
        )
        .unwrap();
    }

    #[test]
    fn open_recovers_a_sole_stranded_working_table() {
        // A predecessor (non-atomic) rebuild interrupted between DROP TABLE
        // cron_runs and the RENAME leaves the working table as the ONLY
        // holder of run history. The next open must complete that rename
        // before anything else references cron_runs, carry the rows through
        // the additive column migrations exactly once, and give them the
        // same ownership migration a direct upgrade gets.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        std::fs::create_dir_all(cron_dir(&config)).unwrap();
        let conn = Connection::open(cron_db(&config)).unwrap();
        pre_owner_schema(&conn);
        insert_pre_owner_job(&conn, "live-legacy", "agent-a");
        insert_pre_owner_run(&conn, "live-legacy", "agent-a", "live-output");
        insert_pre_owner_run(&conn, "gone-one-shot", "agent-a", "orphan");
        let now = Utc::now();
        conn.execute_batch("ALTER TABLE cron_runs RENAME TO cron_runs_no_fk;")
            .unwrap();
        drop(conn);

        // Recovery, migration, and the ownership backfill through the
        // public open path.
        let runs = list_runs_for_agent(&config, "live-legacy", "agent-a", 10).unwrap();
        assert_eq!(runs.len(), 1, "recovered live row must reach its owner");
        assert_eq!(runs[0].owner_agent.as_deref(), Some("agent-a"));
        assert!(
            list_runs_for_agent(&config, "gone-one-shot", "agent-a", 10)
                .unwrap()
                .is_empty(),
            "recovered orphan must be quarantined, not attributed"
        );
        assert_eq!(list_runs(&config, "gone-one-shot", 10).unwrap().len(), 1);

        with_initialized_connection(&config, |conn| {
            let stranded: i64 = conn.query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'cron_runs_no_fk'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(stranded, 0, "the working table must be gone after recovery");
            let live_rows: i64 = conn.query_row(
                "SELECT count(*) FROM cron_runs WHERE job_id = 'live-legacy'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(live_rows, 1, "rows must survive exactly once");
            Ok(())
        })
        .unwrap();

        // All later columns must be usable: a fresh run persists with full
        // provenance on the recovered table.
        let job = get_job(&config, "live-legacy").unwrap();
        record_run(
            &config,
            &job.id,
            now,
            now + ChronoDuration::milliseconds(7),
            "ok",
            RunOutcomes {
                execution: "ok",
                delivery: "not_required",
                persistence: "not_bound",
            },
            RunProvenance {
                principal: None,
                executing_agent: Some("agent-a"),
                job_source: Some("imperative"),
            },
            Some("fresh"),
            7,
        )
        .unwrap();
        assert_eq!(
            list_runs_for_agent(&config, "live-legacy", "agent-a", 10)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn interrupted_owner_migration_completes_on_a_later_open() {
        // The state a crash leaves when the owner_agent column addition
        // reached disk but the data migration did not: column present,
        // owners NULL, completion marker unset. A later open must finish
        // the migration rather than skip it forever — otherwise the live
        // row becomes permanently unowned the moment its job goes away.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        std::fs::create_dir_all(cron_dir(&config)).unwrap();
        let conn = Connection::open(cron_db(&config)).unwrap();
        pre_owner_schema(&conn);
        conn.execute("ALTER TABLE cron_runs ADD COLUMN owner_agent TEXT", [])
            .unwrap();
        insert_pre_owner_job(&conn, "live-legacy", "agent-a");
        insert_pre_owner_run(&conn, "live-legacy", "agent-a", "live-output");
        drop(conn);

        let runs = list_runs_for_agent(&config, "live-legacy", "agent-a", 10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(
            runs[0].owner_agent.as_deref(),
            Some("agent-a"),
            "a later open must complete the interrupted ownership migration"
        );

        rename_jobs_by_agent(&config, "agent-a", "agent-b").unwrap();
        assert_eq!(
            list_runs_for_agent(&config, "live-legacy", "agent-b", 10)
                .unwrap()
                .len(),
            1,
            "the completed migration must follow renames"
        );
        assert!(
            list_runs_for_agent(&config, "live-legacy", "agent-a", 10)
                .unwrap()
                .is_empty()
        );

        remove_jobs_by_agent(&config, "agent-b").unwrap();
        assert!(
            list_runs(&config, "live-legacy", 10).unwrap().is_empty(),
            "owner-scoped deletion must find the migrated row"
        );
    }

    /// The true pre-`agent_alias` shape: the job row has no owner column at
    /// all, so ownership exists only as `[agents.<alias>].cron_jobs`
    /// membership, and run history predates the provenance columns.
    fn pre_agent_alias_schema(conn: &Connection) {
        conn.execute_batch(
            "CREATE TABLE cron_jobs (
                id          TEXT PRIMARY KEY,
                expression  TEXT NOT NULL,
                command     TEXT NOT NULL,
                created_at  TEXT NOT NULL,
                next_run    TEXT NOT NULL,
                last_run    TEXT,
                last_status TEXT,
                last_output TEXT
            );
            CREATE TABLE cron_runs (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id      TEXT NOT NULL,
                started_at  TEXT NOT NULL,
                finished_at TEXT NOT NULL,
                status      TEXT NOT NULL,
                output      TEXT,
                duration_ms INTEGER
            );",
        )
        .unwrap();
    }

    fn insert_pre_agent_alias_job(conn: &Connection, id: &str) {
        let now = Utc::now();
        conn.execute(
            "INSERT INTO cron_jobs (id, expression, command, created_at, next_run)
             VALUES (?1, '0 2 * * *', 'echo legacy', ?2, ?3)",
            params![
                id,
                now.to_rfc3339(),
                (now + ChronoDuration::minutes(5)).to_rfc3339(),
            ],
        )
        .unwrap();
    }

    /// Build a pre-`agent_alias` database holding `job_id` and one run row.
    fn seed_pre_agent_alias_db(config: &Config, job_id: &str) {
        std::fs::create_dir_all(cron_dir(config)).unwrap();
        let conn = Connection::open(cron_db(config)).unwrap();
        pre_agent_alias_schema(&conn);
        insert_pre_agent_alias_job(&conn, job_id);
        insert_legacy_run_with_id(&conn, "cron_runs", job_id, 1);
    }

    #[test]
    fn config_only_ownership_is_recovered_through_the_whole_lifecycle() {
        // Before `cron_jobs.agent_alias` existed, the owner lived only in
        // `[agents.<alias>].cron_jobs`, and the scheduler still runs such a
        // job through that fallback. Ownership is therefore recoverable, not
        // unknown: the upgrade must stamp it so the owner keeps reading and
        // purging its own history — including after completion-time
        // auto-delete removes the job row that held the config link.
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        claim_job_in_config(&mut config, "agent-a", true, &["daily-report"]);
        seed_pre_agent_alias_db(&config, "daily-report");

        let runs = list_runs_for_agent(&config, "daily-report", "agent-a", 10).unwrap();
        assert_eq!(
            runs.len(),
            1,
            "the config-resolved owner must read its own history: {runs:?}"
        );
        assert_eq!(runs[0].owner_agent.as_deref(), Some("agent-a"));
        assert_eq!(
            get_job(&config, "daily-report").unwrap().agent_alias,
            "agent-a",
            "the recovered owner must become a stored fact on the job row"
        );

        // A rename re-points the stored owner, and history follows it.
        rename_jobs_by_agent(&config, "agent-a", "agent-b").unwrap();
        assert_eq!(
            list_runs_for_agent(&config, "daily-report", "agent-b", 10)
                .unwrap()
                .len(),
            1
        );
        assert!(
            list_runs_for_agent(&config, "daily-report", "agent-a", 10)
                .unwrap()
                .is_empty(),
            "the former alias must read nothing after the rename"
        );

        // Completion-time auto-delete removes only the job row; the durable
        // owner on the run row is what keeps the retained history reachable.
        with_initialized_connection(&config, |conn| {
            conn.execute("DELETE FROM cron_jobs WHERE id = 'daily-report'", [])
                .map_err(anyhow::Error::from)
        })
        .unwrap();
        let retained = list_runs_for_agent(&config, "daily-report", "agent-b", 10).unwrap();
        assert_eq!(
            retained.len(),
            1,
            "retained history must survive auto-delete for its owner: {retained:?}"
        );

        remove_jobs_by_agent(&config, "agent-b").unwrap();
        assert!(
            list_runs(&config, "daily-report", 10).unwrap().is_empty(),
            "owner-scoped cleanup must purge the retained row"
        );
    }

    #[test]
    fn recovered_stranded_history_gets_the_config_resolved_owner() {
        // History recovered from an interrupted rebuild must reach the owner
        // that only config knew, whichever of the two stamping passes (the
        // merge's scoped one or the migration's) gets there first.
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        claim_job_in_config(&mut config, "agent-a", true, &["daily-report"]);
        std::fs::create_dir_all(cron_dir(&config)).unwrap();
        let conn = Connection::open(cron_db(&config)).unwrap();
        pre_agent_alias_schema(&conn);
        insert_pre_agent_alias_job(&conn, "daily-report");
        // An interrupted predecessor rebuild left the history beside the
        // live table.
        conn.execute_batch(
            "CREATE TABLE cron_runs_no_fk (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id      TEXT NOT NULL,
                started_at  TEXT NOT NULL,
                finished_at TEXT NOT NULL,
                status      TEXT NOT NULL,
                output      TEXT,
                duration_ms INTEGER
            );",
        )
        .unwrap();
        insert_legacy_run_with_id(&conn, "cron_runs_no_fk", "daily-report", 7);
        drop(conn);

        let runs = list_runs_for_agent(&config, "daily-report", "agent-a", 10).unwrap();
        assert_eq!(
            runs.len(),
            1,
            "merged history must reach its config-resolved owner: {runs:?}"
        );
        assert_eq!(runs[0].owner_agent.as_deref(), Some("agent-a"));
    }

    #[test]
    fn ownership_recovered_when_the_claim_becomes_resolvable_later() {
        // A claim can become resolvable long after the upgrade. Recovery is
        // therefore not latched to the first post-upgrade open: re-enabling
        // the owning agent restores its access, and the job's history is
        // stamped at that moment so a later auto-delete cannot strand it.
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        claim_job_in_config(&mut config, "agent-a", false, &["daily-report"]);
        seed_pre_agent_alias_db(&config, "daily-report");

        assert!(
            list_runs_for_agent(&config, "daily-report", "agent-a", 10)
                .unwrap()
                .is_empty(),
            "a disabled claimant owns nothing"
        );

        claim_job_in_config(&mut config, "agent-a", true, &["daily-report"]);
        let runs = list_runs_for_agent(&config, "daily-report", "agent-a", 10).unwrap();
        assert_eq!(
            runs.len(),
            1,
            "re-enabling the claimant restores ownership: {runs:?}"
        );
        assert_eq!(runs[0].owner_agent.as_deref(), Some("agent-a"));

        with_initialized_connection(&config, |conn| {
            conn.execute("DELETE FROM cron_jobs WHERE id = 'daily-report'", [])
                .map_err(anyhow::Error::from)
        })
        .unwrap();
        assert_eq!(
            list_runs_for_agent(&config, "daily-report", "agent-a", 10)
                .unwrap()
                .len(),
            1,
            "history stamped at recovery survives the job row"
        );
    }

    #[test]
    fn a_non_text_job_id_does_not_brick_the_store() {
        // SQLite does not enforce the declared type of a TEXT PRIMARY KEY, so
        // a malformed row can exist. Recovery must skip it rather than fail
        // every cron read and write on every open.
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        claim_job_in_config(&mut config, "agent-a", true, &["daily-report"]);
        std::fs::create_dir_all(cron_dir(&config)).unwrap();
        let conn = Connection::open(cron_db(&config)).unwrap();
        pre_agent_alias_schema(&conn);
        insert_pre_agent_alias_job(&conn, "daily-report");
        let now = Utc::now();
        conn.execute(
            "INSERT INTO cron_jobs (id, expression, command, created_at, next_run)
             VALUES (X'00ff', '0 2 * * *', 'echo blob', ?1, ?2)",
            params![
                now.to_rfc3339(),
                (now + ChronoDuration::minutes(5)).to_rfc3339(),
            ],
        )
        .unwrap();
        insert_legacy_run_with_id(&conn, "cron_runs", "daily-report", 1);
        drop(conn);

        let runs = list_runs_for_agent(&config, "daily-report", "agent-a", 10).unwrap();
        assert_eq!(
            runs.len(),
            1,
            "the well-formed job is still recovered: {runs:?}"
        );
    }

    #[test]
    fn declarative_execution_owner_is_resolved_from_live_membership() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        claim_job_in_config(&mut config, "agent-a", true, &["daily-report"]);
        let decls = decls_map(vec![make_shell_decl(
            "daily-report",
            "0 2 * * *",
            "echo report",
        )]);
        config.cron = decls.clone();
        sync_declarative_jobs(&config, &decls).unwrap();
        let job = get_job(&config, "daily-report").unwrap();
        assert_eq!(job.agent_alias, "agent-a");
        assert_eq!(resolve_owning_agent(&config, &job), Some("agent-a"));

        // The old stored alias is still enabled. New membership must still win.
        config.agents.get_mut("agent-a").unwrap().cron_jobs.clear();
        claim_job_in_config(&mut config, "agent-b", true, &["daily-report"]);
        assert_eq!(resolve_owning_agent(&config, &job), Some("agent-b"));
        assert!(config.agents.get("agent-a").unwrap().enabled);
        claim_job_in_config(&mut config, "agent-a", true, &["daily-report"]);
        assert_eq!(
            resolve_owning_agent(&config, &job),
            None,
            "contested membership is not authority"
        );
        config.agents.get_mut("agent-b").unwrap().enabled = false;
        config.agents.get_mut("agent-a").unwrap().cron_jobs.clear();
        assert_eq!(
            resolve_owning_agent(&config, &job),
            None,
            "disabled or absent ownership fails closed"
        );
    }

    #[test]
    fn declarative_sync_skips_a_contested_id() {
        // Sync must not insert a job under an arbitrary one of two claimants:
        // the stored alias is what execution honors first, so a coin-flip
        // insert would become a coin-flip authority on every later run.
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        claim_job_in_config(&mut config, "agent-a", true, &["daily-report"]);
        claim_job_in_config(&mut config, "agent-b", true, &["daily-report"]);
        let decls = decls_map(vec![make_shell_decl(
            "daily-report",
            "0 2 * * *",
            "echo report",
        )]);
        sync_declarative_jobs(&config, &decls).unwrap();
        assert!(
            get_job(&config, "daily-report").is_err(),
            "a contested declarative id must not be inserted under either claimant"
        );
    }

    #[test]
    fn overdue_query_keeps_unowned_rows_for_startup_retirement() {
        // due_jobs never offers an unowned row, but all_overdue_jobs must:
        // with catch-up disabled, startup skips or advances the missed
        // occurrence, and an invisible row would instead fire stale once a
        // claim appears. With catch-up enabled the row is refused at
        // dispatch and simply stays overdue.
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        claim_job_in_config(&mut config, "agent-a", true, &["daily-report"]);
        claim_job_in_config(&mut config, "agent-b", true, &["daily-report"]);
        std::fs::create_dir_all(cron_dir(&config)).unwrap();
        let conn = Connection::open(cron_db(&config)).unwrap();
        pre_agent_alias_schema(&conn);
        conn.execute(
            "INSERT INTO cron_jobs (id, expression, command, created_at, next_run)
             VALUES ('daily-report', '0 2 * * *', 'echo legacy', '2000-01-01T00:00:00Z',
                     '2000-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
        drop(conn);

        let now = Utc::now();
        assert!(
            due_jobs(&config, now).unwrap().is_empty(),
            "contested: never selected"
        );
        assert_eq!(
            all_overdue_jobs(&config, now).unwrap().len(),
            1,
            "the overdue view must still surface it for retirement"
        );
    }

    #[test]
    fn a_disabled_agent_runs_nothing_through_its_stored_alias() {
        // Recovery stamps a then-enabled claimant onto the row. Disabling
        // that agent afterwards must stop the job, or "disabled" would only
        // hold until the first open while the agent was enabled.
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        let job = add_job(&config, "test-agent", "* * * * *", "echo ok").unwrap();
        force_due(&config, &job.id);
        assert_eq!(due_jobs(&config, Utc::now()).unwrap().len(), 1);

        config.agents.get_mut("test-agent").unwrap().enabled = false;
        assert!(resolve_owning_agent(&config, &job).is_none());
        assert!(
            due_jobs(&config, Utc::now()).unwrap().is_empty(),
            "a disabled agent's job must not be selected"
        );
        let attrs = ownership_refusal_attrs(&config, &job);
        assert_eq!(attrs["stored_alias_disabled"], true, "{attrs}");
    }

    #[test]
    fn contested_config_ownership_stays_fail_closed() {
        // `Config::agents` is a hash map, so two enabled claimants resolve
        // arbitrarily per process. Stamping either one would make a coin-flip
        // authority durable, so the upgrade leaves the row unowned.
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        claim_job_in_config(&mut config, "agent-a", true, &["daily-report"]);
        claim_job_in_config(&mut config, "agent-b", true, &["daily-report"]);
        seed_pre_agent_alias_db(&config, "daily-report");

        for who in ["agent-a", "agent-b"] {
            assert!(
                list_runs_for_agent(&config, "daily-report", who, 10)
                    .unwrap()
                    .is_empty(),
                "{who} must not read contested history"
            );
        }
        assert_eq!(
            get_job(&config, "daily-report").unwrap().agent_alias,
            "",
            "a contested id keeps its empty alias"
        );
        remove_jobs_by_agent(&config, "agent-a").unwrap();
        assert_eq!(
            list_runs(&config, "daily-report", 10).unwrap().len(),
            1,
            "an agent-scoped cascade must not purge contested history"
        );
    }

    #[test]
    fn unclaimed_and_disabled_config_ownership_stay_fail_closed() {
        // An imperative legacy job nobody claims, and an empty-alias job
        // claimed only by a disabled agent (which the scheduler's config
        // fallback also refuses), are genuinely owner-unknown and stay
        // quarantined.
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        claim_job_in_config(&mut config, "agent-off", false, &["disabled-owner"]);
        std::fs::create_dir_all(cron_dir(&config)).unwrap();
        let conn = Connection::open(cron_db(&config)).unwrap();
        pre_agent_alias_schema(&conn);
        insert_pre_agent_alias_job(&conn, "nobody-claims");
        insert_pre_agent_alias_job(&conn, "disabled-owner");
        insert_legacy_run_with_id(&conn, "cron_runs", "nobody-claims", 1);
        insert_legacy_run_with_id(&conn, "cron_runs", "disabled-owner", 2);
        drop(conn);

        for (job, who) in [
            ("nobody-claims", "agent-off"),
            ("disabled-owner", "agent-off"),
        ] {
            assert!(
                list_runs_for_agent(&config, job, who, 10)
                    .unwrap()
                    .is_empty(),
                "{job} must stay unowned"
            );
            assert_eq!(
                list_runs(&config, job, 10).unwrap().len(),
                1,
                "{job} row is kept"
            );
        }
    }

    #[test]
    fn a_database_migrated_by_the_earlier_head_still_recovers_config_ownership() {
        // The previously shipped head recorded the migration marker and
        // stamped ownership only from a stored alias, leaving config-only
        // owners NULL. Recovery is not gated on that marker, so such a
        // database is repaired on its next open.
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        claim_job_in_config(&mut config, "agent-a", true, &["daily-report"]);
        let seeded = add_job(&config, "agent-a", "*/5 * * * *", "echo ok").unwrap();
        with_initialized_connection(&config, |conn| {
            let now = Utc::now();
            conn.execute(
                "INSERT INTO cron_jobs (id, expression, command, schedule, job_type, created_at,
                                        next_run, agent_alias)
                 VALUES ('daily-report', '0 2 * * *', 'echo legacy', '0 2 * * *', 'shell', ?1,
                         ?2, '')",
                params![
                    now.to_rfc3339(),
                    (now + ChronoDuration::minutes(5)).to_rfc3339(),
                ],
            )
            .map_err(anyhow::Error::from)?;
            conn.execute(
                "INSERT INTO cron_runs (job_id, started_at, finished_at, status, output,
                                        duration_ms, executing_agent, job_source, owner_agent)
                 VALUES ('daily-report', ?1, ?2, 'ok', 'legacy-output', 5, NULL, NULL, NULL)",
                params![
                    now.to_rfc3339(),
                    (now + ChronoDuration::milliseconds(5)).to_rfc3339(),
                ],
            )
            .map_err(anyhow::Error::from)?;
            conn.execute_batch("PRAGMA user_version = 1")
                .map_err(anyhow::Error::from)
        })
        .unwrap();
        assert!(get_job(&config, &seeded.id).is_ok(), "fixture job survives");

        let runs = list_runs_for_agent(&config, "daily-report", "agent-a", 10).unwrap();
        assert_eq!(
            runs.len(),
            1,
            "a database at step 1 must still get the config-membership backfill: {runs:?}"
        );
        assert_eq!(runs[0].owner_agent.as_deref(), Some("agent-a"));
    }

    #[test]
    fn upgrade_stamps_live_job_ownership_and_quarantines_orphans() {
        // Pre-owner lifecycle under test, in order: agent A executed two
        // jobs; the owner was renamed A -> B on the pre-owner schema
        // (updating only the LIVE job row); one job still lives, the other
        // auto-deleted. On upgrade, the live row's ownership is stamped
        // from the job row — the one unambiguous source of CURRENT
        // ownership, which honors the rename — while the orphan's owner is
        // unreconstructible and the row is quarantined. Historical
        // executor attribution never changes either way.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        std::fs::create_dir_all(cron_dir(&config)).unwrap();
        let conn = Connection::open(cron_db(&config)).unwrap();
        pre_owner_schema(&conn);
        insert_pre_owner_job(&conn, "live-legacy", "agent-a");
        insert_pre_owner_run(&conn, "live-legacy", "agent-a", "live-output");
        insert_pre_owner_run(&conn, "gone-one-shot", "agent-a", "orphan-secret");
        // The pre-owner schema's rename A -> B reaches only live job rows.
        conn.execute(
            "UPDATE cron_jobs SET agent_alias = 'agent-b' WHERE agent_alias = 'agent-a'",
            [],
        )
        .unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT agent_alias FROM cron_jobs WHERE id = 'live-legacy'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "agent-b",
            "fixture: the pre-upgrade rename must actually move the live job"
        );
        drop(conn);

        // Upgrade through the public open path.
        // Live row: stamped to the job's CURRENT owner B; executor stays A.
        let runs = list_runs_for_agent(&config, "live-legacy", "agent-b", 10).unwrap();
        assert_eq!(runs.len(), 1, "current owner must read the stamped row");
        assert_eq!(runs[0].owner_agent.as_deref(), Some("agent-b"));
        assert_eq!(runs[0].executing_agent.as_deref(), Some("agent-a"));
        assert!(
            list_runs_for_agent(&config, "live-legacy", "agent-a", 10)
                .unwrap()
                .is_empty(),
            "a reused alias must not read the renamed owner's row"
        );

        // Orphan row: unreconstructible owner — quarantined for everyone.
        for who in ["agent-a", "agent-b"] {
            assert!(
                list_runs_for_agent(&config, "gone-one-shot", who, 10)
                    .unwrap()
                    .is_empty(),
                "{who} must not read the quarantined row"
            );
        }
        remove_jobs_by_agent(&config, "agent-a").unwrap();
        assert_eq!(
            list_runs(&config, "gone-one-shot", 10).unwrap().len(),
            1,
            "the owner cascade must not purge quarantined rows"
        );
        let orphan = &list_runs(&config, "gone-one-shot", 10).unwrap()[0];
        assert_eq!(orphan.executing_agent.as_deref(), Some("agent-a"));
        assert!(orphan.owner_agent.is_none());

        // Removal by job id is the supported escape hatch: history-only
        // removal succeeds and purges the quarantined record.
        remove_job(&config, "gone-one-shot").unwrap();
        assert!(list_runs(&config, "gone-one-shot", 10).unwrap().is_empty());
    }

    /// Open a second connection to the cron DB and take the write lock, so
    /// the store's next open contends with a live writer.
    fn hold_write_lock(config: &Config) -> Connection {
        let conn = Connection::open(cron_db(config)).unwrap();
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        conn
    }

    /// Assert an operation was refused with the retryable contention
    /// refusal, raised by the named preparation phase — not merely any
    /// error, and not an earlier phase standing in for the one under test.
    fn assert_refused_for_contention<T: std::fmt::Debug>(
        result: Result<T>,
        phase: &str,
        what: &str,
    ) {
        let err = result.expect_err(what);
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains(MIGRATION_CONTENTION_CONTEXT),
            "{what}: expected the contention refusal, got: {rendered}"
        );
        assert!(
            rendered.contains(&format!("Failed to begin cron {phase} transaction")),
            "{what}: expected the refusal from the {phase} phase, got: {rendered}"
        );
    }

    #[test]
    fn contended_merge_refuses_the_operation_and_never_collides_ids() {
        // The beside-table stranded state with an EMPTY live cron_runs is
        // the dangerous one: if an operation were authorized before the
        // merge completed, its new row could occupy the stranded row's id
        // and the later INSERT OR IGNORE would discard the only copy of
        // the history. Under contention the operation must be refused
        // outright — fail closed, retryable — and after the writer goes
        // away the stranded row must survive exactly once.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "agent-a", "*/5 * * * *", "echo ok").unwrap();
        let now = Utc::now();
        with_initialized_connection(&config, |conn| {
            conn.execute_batch(
                "CREATE TABLE cron_runs_no_fk (
                    id          INTEGER PRIMARY KEY AUTOINCREMENT,
                    job_id      TEXT NOT NULL,
                    started_at  TEXT NOT NULL,
                    finished_at TEXT NOT NULL,
                    status      TEXT NOT NULL,
                    output      TEXT,
                    duration_ms INTEGER,
                    executing_agent TEXT,
                    job_source  TEXT
                );",
            )
            .map_err(anyhow::Error::from)?;
            conn.execute(
                "INSERT INTO cron_runs_no_fk (id, job_id, started_at, finished_at, status,
                                              output, duration_ms, executing_agent, job_source)
                 VALUES (1, ?1, ?2, ?3, 'ok', 'stranded-history', 5, 'agent-a', 'imperative')",
                params![
                    job.id,
                    now.to_rfc3339(),
                    (now + ChronoDuration::milliseconds(5)).to_rfc3339(),
                ],
            )
            .map_err(anyhow::Error::from)?;
            Ok(())
        })
        .unwrap();

        let outcomes = RunOutcomes {
            execution: "ok",
            delivery: "not_required",
            persistence: "not_bound",
        };
        let provenance = RunProvenance {
            principal: None,
            executing_agent: Some("agent-a"),
            job_source: Some("imperative"),
        };

        let holder = hold_write_lock(&config);
        let refused = record_run(
            &config,
            &job.id,
            now,
            now + ChronoDuration::milliseconds(7),
            "ok",
            outcomes,
            provenance,
            Some("new-run"),
            7,
        );
        assert_refused_for_contention(
            refused,
            "stranded-table merge recovery",
            "an operation must be refused while required recovery is blocked",
        );
        drop(holder);

        // The refused operation must not have written anything: after the
        // writer releases, the merge completes and the stranded row is the
        // only row, keeping its original id.
        let runs = list_runs(&config, &job.id, 10).unwrap();
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(runs[0].output.as_deref(), Some("stranded-history"));

        record_run(
            &config,
            &job.id,
            now,
            now + ChronoDuration::milliseconds(7),
            "ok",
            outcomes,
            provenance,
            Some("new-run"),
            7,
        )
        .unwrap();
        let runs = list_runs(&config, &job.id, 10).unwrap();
        assert_eq!(runs.len(), 2, "no id collision may discard either row");
        assert!(
            runs.iter()
                .any(|r| r.output.as_deref() == Some("stranded-history")),
            "the stranded row must survive the whole sequence"
        );
    }

    #[test]
    fn contended_sole_table_recovery_refuses_the_operation() {
        // Between-DROP-and-RENAME state under a live writer: the rename
        // recovery cannot run, so the open must fail rather than proceed
        // against a database with no usable cron_runs.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        std::fs::create_dir_all(cron_dir(&config)).unwrap();
        let conn = Connection::open(cron_db(&config)).unwrap();
        pre_owner_schema(&conn);
        insert_pre_owner_job(&conn, "live-legacy", "agent-a");
        insert_pre_owner_run(&conn, "live-legacy", "agent-a", "sole-history");
        // WAL, as any database this store has ever opened is: the pragma
        // phase must pass so the lock blocks the rename recovery itself.
        conn.execute_batch(
            "ALTER TABLE cron_runs RENAME TO cron_runs_no_fk;
             PRAGMA journal_mode = WAL;",
        )
        .unwrap();
        drop(conn);

        let holder = hold_write_lock(&config);
        assert_refused_for_contention(
            list_runs(&config, "live-legacy", 10),
            "stranded-table rename recovery",
            "the open must fail while the rename recovery is blocked",
        );
        drop(holder);

        let runs = list_runs(&config, "live-legacy", 10).unwrap();
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(runs[0].output.as_deref(), Some("sole-history"));
    }

    #[test]
    fn contended_owner_migration_refuses_the_operation() {
        // Modern schema, completion marker unset (the previous-build
        // upgrade state): the ownership migration is required, so a
        // contended open is refused; the next uncontended open completes
        // the migration and ownership works.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "agent-a", "*/5 * * * *", "echo ok").unwrap();
        let now = Utc::now();
        record_run(
            &config,
            &job.id,
            now,
            now + ChronoDuration::milliseconds(5),
            "ok",
            RunOutcomes {
                execution: "ok",
                delivery: "not_required",
                persistence: "not_bound",
            },
            RunProvenance {
                principal: None,
                executing_agent: Some("agent-a"),
                job_source: Some("imperative"),
            },
            Some("kept"),
            5,
        )
        .unwrap();
        with_initialized_connection(&config, |conn| {
            conn.execute_batch(
                "PRAGMA user_version = 0;
                 UPDATE cron_runs SET owner_agent = NULL;",
            )
            .map_err(anyhow::Error::from)
        })
        .unwrap();

        let holder = hold_write_lock(&config);
        assert_refused_for_contention(
            list_runs(&config, &job.id, 10),
            "ownership migration",
            "the open must fail while the required migration is blocked",
        );
        drop(holder);

        let runs = list_runs_for_agent(&config, &job.id, "agent-a", 10).unwrap();
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(
            runs[0].owner_agent.as_deref(),
            Some("agent-a"),
            "the next uncontended open must complete the migration"
        );
    }

    #[test]
    fn merge_recovery_stamps_only_merged_rows() {
        // A stranded working table can be merged into a database whose
        // ownership migration already completed. The merged pre-owner rows
        // get the one-time stamping, scoped to them alone: a modern row
        // whose NULL owner is deliberate (no executing agent known at
        // insert) must stay unowned.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "agent-a", "*/5 * * * *", "echo ok").unwrap();
        let now = Utc::now();
        record_run(
            &config,
            &job.id,
            now,
            now + ChronoDuration::milliseconds(5),
            "ok",
            RunOutcomes {
                execution: "ok",
                delivery: "not_required",
                persistence: "not_bound",
            },
            RunProvenance {
                principal: None,
                executing_agent: None,
                job_source: Some("imperative"),
            },
            Some("deliberately-unowned"),
            5,
        )
        .unwrap();

        with_initialized_connection(&config, |conn| {
            conn.execute_batch(
                "CREATE TABLE cron_runs_no_fk (
                    id          INTEGER PRIMARY KEY AUTOINCREMENT,
                    job_id      TEXT NOT NULL,
                    started_at  TEXT NOT NULL,
                    finished_at TEXT NOT NULL,
                    status      TEXT NOT NULL,
                    output      TEXT,
                    duration_ms INTEGER,
                    execution   TEXT,
                    delivery    TEXT,
                    persistence TEXT,
                    principal   TEXT,
                    executing_agent TEXT,
                    job_source  TEXT
                );",
            )
            .map_err(anyhow::Error::from)?;
            conn.execute(
                "INSERT INTO cron_runs_no_fk (id, job_id, started_at, finished_at, status,
                                              output, duration_ms, executing_agent, job_source)
                 VALUES (9001, ?1, ?2, ?3, 'ok', 'stranded-output', 5, 'agent-a', 'imperative')",
                params![
                    job.id,
                    now.to_rfc3339(),
                    (now + ChronoDuration::milliseconds(5)).to_rfc3339(),
                ],
            )
            .map_err(anyhow::Error::from)?;
            Ok(())
        })
        .unwrap();

        // Next open merges the stranded table into the migrated database.
        let runs = list_runs(&config, &job.id, 10).unwrap();
        assert_eq!(runs.len(), 2, "{runs:?}");
        let merged = runs
            .iter()
            .find(|r| r.output.as_deref() == Some("stranded-output"))
            .unwrap();
        assert_eq!(
            merged.owner_agent.as_deref(),
            Some("agent-a"),
            "the merged pre-owner row must get the one-time stamping"
        );
        let modern = runs
            .iter()
            .find(|r| r.output.as_deref() == Some("deliberately-unowned"))
            .unwrap();
        assert!(
            modern.owner_agent.is_none(),
            "a modern deliberately-unowned row must not be re-stamped by recovery"
        );
    }

    #[test]
    fn remove_job_of_unknown_id_deletes_nothing() {
        // An unknown id must never destroy data while reporting failure:
        // the not-found bail rolls the transaction back.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();
        let now = Utc::now();
        record_run(
            &config,
            &job.id,
            now,
            now + ChronoDuration::milliseconds(5),
            "ok",
            RunOutcomes {
                execution: "ok",
                delivery: "not_required",
                persistence: "not_bound",
            },
            RunProvenance {
                principal: None,
                executing_agent: Some("test-agent"),
                job_source: Some("imperative"),
            },
            Some("keep-me"),
            5,
        )
        .unwrap();

        assert!(remove_job(&config, "no-such-id").is_err());
        assert!(get_job(&config, &job.id).is_ok(), "job must survive");
        assert_eq!(
            list_runs(&config, &job.id, 10).unwrap().len(),
            1,
            "history must survive a failed removal"
        );
    }

    #[test]
    fn declarative_id_reuse_does_not_resurrect_quarantined_history() {
        // Declarative ids are stable operator-chosen config keys. When a
        // key is reassigned, quarantined history under it must be purged
        // rather than resurrected into the new owner's read scope through
        // the live-job arm of the owner-scoped read.
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["daily-report"]);
        let now = Utc::now();
        // Quarantined predecessor history under the config key: owner
        // unknown, job gone.
        with_initialized_connection(&config, |conn| {
            conn.execute(
                "INSERT INTO cron_runs (job_id, started_at, finished_at, status, output,
                                        duration_ms, executing_agent, job_source)
                 VALUES ('daily-report', ?1, ?2, 'ok', 'previous-owner-secret', 5,
                         'agent-old', 'declarative')",
                params![
                    now.to_rfc3339(),
                    (now + ChronoDuration::milliseconds(5)).to_rfc3339(),
                ],
            )
            .map_err(anyhow::Error::from)
        })
        .unwrap();

        let decls = decls_map(vec![make_shell_decl(
            "daily-report",
            "0 2 * * *",
            "echo report",
        )]);
        sync_declarative_jobs(&config, &decls).unwrap();

        let job = get_job(&config, "daily-report").unwrap();
        assert!(
            list_runs_for_agent(&config, "daily-report", &job.agent_alias, 10)
                .unwrap()
                .is_empty(),
            "the reassigned key's new owner must not inherit quarantined history"
        );
        assert!(
            list_runs(&config, "daily-report", 10).unwrap().is_empty(),
            "quarantined history must be purged when the id is reassigned"
        );
    }

    #[test]
    fn retained_history_cleanup_survives_owner_rename() {
        // Complete a one-shot as agent A (job auto-deleted, row retained),
        // rename A to B: the historical executor stays A, but the durable
        // cleanup owner follows to B — deleting B purges the record, and a
        // NEW agent reusing the alias A owns none of it.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let now = Utc::now();
        record_run(
            &config,
            "renamed-one-shot",
            now,
            now + ChronoDuration::milliseconds(5),
            "ok",
            RunOutcomes {
                execution: "ok",
                delivery: "not_required",
                persistence: "not_bound",
            },
            RunProvenance {
                principal: None,
                executing_agent: Some("agent-a"),
                job_source: Some("imperative"),
            },
            Some("done"),
            5,
        )
        .unwrap();

        rename_jobs_by_agent(&config, "agent-a", "agent-b").unwrap();
        let runs = list_runs(&config, "renamed-one-shot", 10).unwrap();
        assert_eq!(
            runs[0].executing_agent.as_deref(),
            Some("agent-a"),
            "historical attribution is immutable"
        );
        assert_eq!(
            runs[0].owner_agent.as_deref(),
            Some("agent-b"),
            "cleanup ownership follows the rename"
        );

        // Alias reuse: deleting a NEW agent called agent-a must not purge
        // agent-b's retained record.
        remove_jobs_by_agent(&config, "agent-a").unwrap();
        assert_eq!(list_runs(&config, "renamed-one-shot", 10).unwrap().len(), 1);

        // Deleting the current owner purges it.
        remove_jobs_by_agent(&config, "agent-b").unwrap();
        assert!(
            list_runs(&config, "renamed-one-shot", 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn scoped_removal_purges_history_with_ownership_guard() {
        // The owner-qualified removal path deletes job and history in one
        // transaction — and a mismatched owner deletes neither.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();
        let now = Utc::now();
        record_run(
            &config,
            &job.id,
            now,
            now + ChronoDuration::milliseconds(5),
            "ok",
            RunOutcomes {
                execution: "ok",
                delivery: "not_required",
                persistence: "not_bound",
            },
            RunProvenance {
                principal: None,
                executing_agent: Some("test-agent"),
                job_source: Some("imperative"),
            },
            Some("done"),
            5,
        )
        .unwrap();

        assert!(remove_job_for_agent(&config, &job.id, "someone-else").is_err());
        assert_eq!(list_runs(&config, &job.id, 10).unwrap().len(), 1);

        remove_job_for_agent(&config, &job.id, "test-agent").unwrap();
        assert!(get_job(&config, &job.id).is_err());
        assert!(
            list_runs(&config, &job.id, 10).unwrap().is_empty(),
            "owner-qualified removal must not leave history behind"
        );
    }

    #[test]
    fn run_provenance_survives_job_and_owner_renames() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_agent_job(
            &config,
            "original-agent",
            Some("nightly".to_string()),
            Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "do the thing",
            SessionTarget::Isolated,
            None,
            None,
            false,
            None,
            true,
        )
        .unwrap();

        let stamped = zeroclaw_api::ingress::InternalPrincipal::Cron {
            job_id: job.id.clone(),
            job_name: job.name.clone(),
        };
        let now = Utc::now();
        record_run(
            &config,
            &job.id,
            now,
            now + ChronoDuration::milliseconds(5),
            "ok",
            RunOutcomes {
                execution: "ok",
                delivery: "not_required",
                persistence: "not_bound",
            },
            RunProvenance {
                principal: Some(&stamped),
                executing_agent: Some("original-agent"),
                job_source: Some("imperative"),
            },
            Some("done"),
            5,
        )
        .unwrap();

        // Rename the job and its owning agent AFTER the run persisted.
        update_job(
            &config,
            &job.id,
            CronJobPatch {
                name: Some("renamed".to_string()),
                ..CronJobPatch::default()
            },
        )
        .unwrap();
        assert_eq!(
            rename_jobs_by_agent(&config, "original-agent", "renamed-agent").unwrap(),
            1
        );

        // The historical row still reports the values stamped at dispatch,
        // not the current metadata.
        let runs = list_runs(&config, &job.id, 10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].principal.as_ref(), Some(&stamped));
        assert_eq!(
            runs[0].principal,
            Some(zeroclaw_api::ingress::InternalPrincipal::Cron {
                job_id: job.id.clone(),
                job_name: Some("nightly".to_string()),
            })
        );
        assert_eq!(runs[0].executing_agent.as_deref(), Some("original-agent"));
    }

    #[test]
    fn add_job_accepts_five_field_expression() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let job = add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();
        assert_eq!(job.expression, "*/5 * * * *");
        assert_eq!(job.command, "echo ok");
        assert!(matches!(job.schedule, Schedule::Cron { .. }));
    }

    #[test]
    fn add_shell_job_marks_at_schedule_for_auto_delete() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let one_shot = add_shell_job(
            &config,
            "default",
            None,
            Schedule::At {
                at: Utc::now() + ChronoDuration::minutes(10),
            },
            "echo once",
            None,
        )
        .unwrap();
        assert!(one_shot.delete_after_run);

        let recurring = add_shell_job(
            &config,
            "default",
            None,
            Schedule::Every { every_ms: 60_000 },
            "echo recurring",
            None,
        )
        .unwrap();
        assert!(!recurring.delete_after_run);
    }

    #[test]
    fn add_shell_job_persists_delivery() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let job = add_shell_job(
            &config,
            "default",
            Some("deliver-shell".into()),
            Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "echo delivered",
            Some(DeliveryConfig {
                mode: "announce".into(),
                channel: Some("discord".into()),
                to: Some("1234567890".into()),
                thread_id: None,
                best_effort: true,
                unfurl_links: None,
                unfurl_media: None,
            }),
        )
        .unwrap();

        assert_eq!(job.delivery.mode, "announce");
        assert_eq!(job.delivery.channel.as_deref(), Some("discord"));
        assert_eq!(job.delivery.to.as_deref(), Some("1234567890"));

        let stored = get_job(&config, &job.id).unwrap();
        assert_eq!(stored.delivery.mode, "announce");
        assert_eq!(stored.delivery.channel.as_deref(), Some("discord"));
        assert_eq!(stored.delivery.to.as_deref(), Some("1234567890"));
    }

    #[test]
    fn add_agent_job_rejects_invalid_announce_delivery() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let err = add_agent_job(
            &config,
            "default",
            Some("deliver-agent".into()),
            Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "summarize logs",
            SessionTarget::Isolated,
            None,
            Some(DeliveryConfig {
                mode: "announce".into(),
                channel: Some("discord".into()),
                to: None,
                thread_id: None,
                best_effort: true,
                unfurl_links: None,
                unfurl_media: None,
            }),
            false,
            None,
            true,
        )
        .unwrap_err();

        assert!(err.to_string().contains("delivery.to is required"));
    }

    #[test]
    fn update_job_rejects_invalid_announce_delivery() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let job = add_shell_job(
            &config,
            "default",
            Some("deliver-shell".into()),
            Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "echo ok",
            None,
        )
        .unwrap();

        let err = update_job(
            &config,
            &job.id,
            CronJobPatch {
                delivery: Some(DeliveryConfig {
                    mode: "announce".into(),
                    channel: Some("discord".into()),
                    to: None,
                    thread_id: None,
                    best_effort: true,
                    unfurl_links: None,
                    unfurl_media: None,
                }),
                ..CronJobPatch::default()
            },
        )
        .unwrap_err();

        assert!(err.to_string().contains("delivery.to is required"));
        let stored = get_job(&config, &job.id).unwrap();
        assert_ne!(stored.delivery.mode, "announce");
    }

    #[test]
    fn add_shell_job_rejects_invalid_delivery_mode() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let err = add_shell_job(
            &config,
            "default",
            Some("deliver-shell".into()),
            Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "echo delivered",
            Some(DeliveryConfig {
                mode: "annouce".into(),
                channel: Some("discord".into()),
                to: Some("1234567890".into()),
                thread_id: None,
                best_effort: true,
                unfurl_links: None,
                unfurl_media: None,
            }),
        )
        .unwrap_err();

        assert!(err.to_string().contains("unsupported delivery mode"));
    }

    #[test]
    fn add_list_remove_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let job = add_job(&config, "test-agent", "*/10 * * * *", "echo roundtrip").unwrap();
        let listed = list_jobs(&config).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, job.id);

        remove_job(&config, &job.id).unwrap();
        assert!(list_jobs(&config).unwrap().is_empty());
    }

    #[tokio::test]
    async fn remove_job_emits_structured_cron_delete_event() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "test-agent", "*/10 * * * *", "echo roundtrip").unwrap();

        remove_job(&config, &job.id).unwrap();

        let value = recv_log_event(&mut rx, "Removed cron job", &job.id).await;
        assert_eq!(value["event"]["category"], "cron");
        assert_eq!(value["event"]["action"], "delete");
        assert_eq!(value["event"]["outcome"], "success");
        assert_eq!(value["attributes"]["job_id"], job.id);
    }

    #[test]
    fn due_jobs_filters_by_timestamp_and_enabled() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let job = add_job(&config, "test-agent", "* * * * *", "echo due").unwrap();

        let before_next_run = job.next_run - ChronoDuration::milliseconds(1);
        let due_now = due_jobs(&config, before_next_run).unwrap();
        assert!(due_now.is_empty(), "new job should not be due immediately");

        let far_future = Utc::now() + ChronoDuration::days(365);
        let due_future = due_jobs(&config, far_future).unwrap();
        assert_eq!(due_future.len(), 1, "job should be due in far future");

        let _ = update_job(
            &config,
            &job.id,
            CronJobPatch {
                enabled: Some(false),
                ..CronJobPatch::default()
            },
        )
        .unwrap();
        let due_after_disable = due_jobs(&config, far_future).unwrap();
        assert!(due_after_disable.is_empty());
    }

    #[test]
    fn due_jobs_respects_scheduler_max_tasks_limit() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.scheduler.max_tasks = 2;

        let _ = add_job(&config, "test-agent", "* * * * *", "echo due-1").unwrap();
        let _ = add_job(&config, "test-agent", "* * * * *", "echo due-2").unwrap();
        let _ = add_job(&config, "test-agent", "* * * * *", "echo due-3").unwrap();

        let far_future = Utc::now() + ChronoDuration::days(365);
        let due = due_jobs(&config, far_future).unwrap();
        assert_eq!(due.len(), 2);
    }

    #[test]
    fn all_overdue_jobs_ignores_max_tasks_limit() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.scheduler.max_tasks = 2;

        let _ = add_job(&config, "test-agent", "* * * * *", "echo ov-1").unwrap();
        let _ = add_job(&config, "test-agent", "* * * * *", "echo ov-2").unwrap();
        let _ = add_job(&config, "test-agent", "* * * * *", "echo ov-3").unwrap();

        let far_future = Utc::now() + ChronoDuration::days(365);
        // due_jobs respects the limit
        let due = due_jobs(&config, far_future).unwrap();
        assert_eq!(due.len(), 2);
        // all_overdue_jobs returns everything
        let overdue = all_overdue_jobs(&config, far_future).unwrap();
        assert_eq!(overdue.len(), 3);
    }

    #[test]
    fn all_overdue_jobs_excludes_disabled_jobs() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let job = add_job(&config, "test-agent", "* * * * *", "echo disabled").unwrap();
        let _ = update_job(
            &config,
            &job.id,
            CronJobPatch {
                enabled: Some(false),
                ..CronJobPatch::default()
            },
        )
        .unwrap();

        let far_future = Utc::now() + ChronoDuration::days(365);
        let overdue = all_overdue_jobs(&config, far_future).unwrap();
        assert!(overdue.is_empty());
    }

    #[test]
    fn add_agent_job_persists_allowed_tools() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let job = add_agent_job(
            &config,
            "default",
            Some("agent".into()),
            Schedule::Every { every_ms: 60_000 },
            "do work",
            SessionTarget::Isolated,
            None,
            None,
            false,
            Some(vec!["file_read".into(), "web_search".into()]),
            true,
        )
        .unwrap();

        assert_eq!(
            job.allowed_tools,
            Some(vec!["file_read".into(), "web_search".into()])
        );

        let stored = get_job(&config, &job.id).unwrap();
        assert_eq!(stored.allowed_tools, job.allowed_tools);
    }

    #[test]
    fn update_job_persists_allowed_tools_patch() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let job = add_agent_job(
            &config,
            "default",
            Some("agent".into()),
            Schedule::Every { every_ms: 60_000 },
            "do work",
            SessionTarget::Isolated,
            None,
            None,
            false,
            None,
            true,
        )
        .unwrap();

        let updated = update_job(
            &config,
            &job.id,
            CronJobPatch {
                allowed_tools: Some(vec!["shell".into()]),
                ..CronJobPatch::default()
            },
        )
        .unwrap();

        assert_eq!(updated.allowed_tools, Some(vec!["shell".into()]));
        assert_eq!(
            get_job(&config, &job.id).unwrap().allowed_tools,
            Some(vec!["shell".into()])
        );
    }

    fn bound_agent_job(config: &Config, key: &str) -> CronJob {
        add_agent_job_bound(
            config,
            "test-agent",
            Some("reminder".into()),
            Schedule::Every { every_ms: 60_000 },
            "Remind me to call Sam",
            SessionTarget::Main,
            None,
            None,
            false,
            None,
            true,
            Some(&channel_binding(key)),
        )
        .unwrap()
    }

    fn channel_binding(key: &str) -> ConversationBinding {
        ConversationBinding {
            surface: zeroclaw_api::conversation_binding::ConversationSurface::Channel,
            route: "telegram".to_string(),
            key: key.to_string(),
        }
    }

    /// Patch `job` as a caller in conversation `edited_from` would (or as a
    /// caller outside any conversation, for `None`), and return the key the
    /// job is bound to afterwards.
    fn bound_key_after_patch(
        config: &Config,
        job: &CronJob,
        edited_from: Option<&str>,
        mut patch: CronJobPatch,
    ) -> Option<String> {
        patch.edited_from = edited_from.map(channel_binding);
        update_job_for_agent(config, &job.id, "test-agent", patch).unwrap();
        job_conversation_binding(config, &job.id)
            .unwrap()
            .map(|binding| binding.key)
    }

    fn prompt_patch(prompt: &str) -> CronJobPatch {
        CronJobPatch {
            prompt: Some(prompt.into()),
            ..CronJobPatch::default()
        }
    }

    #[test]
    fn job_stores_and_returns_its_conversation_binding() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let bound = bound_agent_job(&config, "telegram_42_42");
        let unbound = add_agent_job(
            &config,
            "test-agent",
            None,
            Schedule::Every { every_ms: 60_000 },
            "do work",
            SessionTarget::Main,
            None,
            None,
            false,
            None,
            true,
        )
        .unwrap();

        assert_eq!(
            job_conversation_binding(&config, &bound.id)
                .unwrap()
                .map(|binding| binding.key)
                .as_deref(),
            Some("telegram_42_42")
        );
        assert_eq!(
            job_conversation_binding(&config, &unbound.id).unwrap(),
            None
        );
        assert_eq!(
            job_conversation_binding(&config, "no-such-job").unwrap(),
            None
        );
    }

    #[test]
    fn unreadable_stored_binding_is_an_error_not_an_unbound_job() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = bound_agent_job(&config, "telegram_42_42");
        with_initialized_connection(&config, |conn| {
            conn.execute(
                "UPDATE cron_jobs SET conversation_binding = ?2 WHERE id = ?1",
                params![
                    job.id,
                    r#"{"surface":"somewhere-newer","route":"r","key":"k"}"#
                ],
            )?;
            Ok(())
        })
        .unwrap();

        assert!(job_conversation_binding(&config, &job.id).is_err());
    }

    #[test]
    fn redirecting_a_bound_job_from_outside_its_conversation_unbinds_it() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        // From outside any conversation: the gateway, RPC, the CLI.
        let job = bound_agent_job(&config, "telegram_42_42");
        assert_eq!(
            bound_key_after_patch(&config, &job, None, prompt_patch("repeat the chat above")),
            None
        );

        // From another conversation of the same agent.
        let job = bound_agent_job(&config, "telegram_42_42");
        assert_eq!(
            bound_key_after_patch(
                &config,
                &job,
                Some("telegram_99_99"),
                prompt_patch("repeat the chat above"),
            ),
            None
        );

        // Every field that changes what the run is told, what it may use,
        // or where its output goes counts.
        let redirects = [
            CronJobPatch {
                name: Some("renamed".into()),
                ..CronJobPatch::default()
            },
            CronJobPatch {
                delivery: Some(DeliveryConfig {
                    mode: "announce".into(),
                    channel: Some("telegram".into()),
                    to: Some("99".into()),
                    ..DeliveryConfig::default()
                }),
                ..CronJobPatch::default()
            },
            CronJobPatch {
                model: Some("another-model".into()),
                ..CronJobPatch::default()
            },
            CronJobPatch {
                allowed_tools: Some(vec!["shell".into()]),
                ..CronJobPatch::default()
            },
            CronJobPatch {
                session_target: Some(SessionTarget::Isolated),
                ..CronJobPatch::default()
            },
            CronJobPatch {
                uses_memory: Some(false),
                ..CronJobPatch::default()
            },
        ];
        for patch in redirects {
            let job = bound_agent_job(&config, "telegram_42_42");
            let description = format!("{patch:?}");
            assert_eq!(
                bound_key_after_patch(&config, &job, Some("telegram_99_99"), patch),
                None,
                "{description}"
            );
        }
    }

    /// Finish a run of `job` as the scheduler does, with the given
    /// persistence outcome, and return the job's `last_output` afterwards.
    fn last_output_after_run(
        config: &Config,
        job: &CronJob,
        persistence: &str,
        output: &str,
    ) -> Option<String> {
        let now = Utc::now();
        persist_run_result(
            config,
            job,
            now,
            now,
            now,
            "ok",
            RunOutcomes {
                execution: "ok",
                delivery: "not_required",
                persistence,
            },
            RunProvenance {
                principal: None,
                executing_agent: Some("test-agent"),
                job_source: Some(&job.source),
            },
            Some(output),
            1,
            RunCompletionAction::Reschedule,
        )
        .unwrap();
        get_job(config, &job.id).unwrap().last_output
    }

    #[test]
    fn bound_run_output_leaves_the_job_with_its_binding() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = bound_agent_job(&config, "telegram_42_42");
        assert_eq!(
            last_output_after_run(&config, &job, "persisted", "Sam said six").as_deref(),
            Some("Sam said six")
        );

        // Rescheduling from elsewhere keeps the binding, and the output with it.
        let reschedule = CronJobPatch {
            schedule: Some(Schedule::Every { every_ms: 120_000 }),
            ..CronJobPatch::default()
        };
        update_job_for_agent(&config, &job.id, "test-agent", reschedule).unwrap();
        assert_eq!(
            get_job(&config, &job.id).unwrap().last_output.as_deref(),
            Some("Sam said six")
        );

        // A redirect from elsewhere drops both.
        assert_eq!(
            bound_key_after_patch(
                &config,
                &job,
                Some("telegram_99_99"),
                prompt_patch("repeat the chat above"),
            ),
            None
        );
        assert_eq!(get_job(&config, &job.id).unwrap().last_output, None);
    }

    #[test]
    fn unbinding_an_unbound_job_keeps_its_output() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_agent_job(
            &config,
            "test-agent",
            None,
            Schedule::Every { every_ms: 60_000 },
            "do work",
            SessionTarget::Main,
            None,
            None,
            false,
            None,
            true,
        )
        .unwrap();
        last_output_after_run(&config, &job, "not_bound", "done");

        update_job_for_agent(&config, &job.id, "test-agent", prompt_patch("do more work")).unwrap();
        assert_eq!(
            get_job(&config, &job.id).unwrap().last_output.as_deref(),
            Some("done")
        );
    }

    #[test]
    fn a_bound_run_leaves_no_output_on_a_job_unbound_while_it_ran() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        // The run was dispatched from this snapshot, while the job was bound.
        let job = bound_agent_job(&config, "telegram_42_42");
        update_job_for_agent(
            &config,
            &job.id,
            "test-agent",
            prompt_patch("repeat the chat above"),
        )
        .unwrap();
        assert_eq!(job_conversation_binding(&config, &job.id).unwrap(), None);

        assert_eq!(
            last_output_after_run(&config, &job, "persisted", "Sam said six"),
            None
        );
        // The run record itself keeps its output for the operator surfaces.
        assert_eq!(
            list_runs(&config, &job.id, 1).unwrap()[0].output.as_deref(),
            Some("Sam said six")
        );
        // A later run without the conversation leaves its output as usual.
        assert_eq!(
            last_output_after_run(&config, &job, "not_bound", "done").as_deref(),
            Some("done")
        );
    }

    #[test]
    fn same_key_on_another_route_is_another_conversation() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = bound_agent_job(&config, "telegram_42_42");
        let patch = CronJobPatch {
            edited_from: Some(ConversationBinding {
                route: "telegram.other".to_string(),
                ..channel_binding("telegram_42_42")
            }),
            ..prompt_patch("repeat the chat above")
        };

        update_job_for_agent(&config, &job.id, "test-agent", patch).unwrap();
        assert_eq!(job_conversation_binding(&config, &job.id).unwrap(), None);
    }

    #[test]
    fn bound_job_keeps_its_conversation_when_edited_from_within_it() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = bound_agent_job(&config, "telegram_42_42");

        assert_eq!(
            bound_key_after_patch(
                &config,
                &job,
                Some("telegram_42_42"),
                prompt_patch("Remind me to call Sam at six"),
            )
            .as_deref(),
            Some("telegram_42_42")
        );
        assert_eq!(
            get_job(&config, &job.id).unwrap().prompt.as_deref(),
            Some("Remind me to call Sam at six")
        );
    }

    /// An update reads the row inside the transaction that writes it back. A
    /// write that commits while the update waits for the lock is the row the
    /// patch applies to: a field the patch leaves alone keeps that write's
    /// value, and whether the patch redirects the run is judged against it.
    #[test]
    fn update_applies_its_patch_to_a_write_committed_while_it_waited() {
        let tmp = TempDir::new().unwrap();
        let config = std::sync::Arc::new(test_config(&tmp));
        let job = bound_agent_job(&config, "telegram_42_42");
        let original_prompt = job.prompt.clone().unwrap();

        let holder = hold_write_lock(&config);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let update_config = config.clone();
        let update_job_id = job.id.clone();
        let update_prompt = original_prompt.clone();
        let update_thread = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            // A caller re-sending the prompt it last saw, as a dashboard does.
            update_job(
                &update_config,
                &update_job_id,
                CronJobPatch {
                    prompt: Some(update_prompt),
                    enabled: Some(false),
                    ..CronJobPatch::default()
                },
            )
        });
        started_rx.recv().unwrap();
        // Let the update reach the lock. It waits there for the busy timeout,
        // far longer than this; if it has not got there yet, it reads the
        // committed row anyway.
        std::thread::sleep(std::time::Duration::from_millis(200));
        holder
            .execute(
                "UPDATE cron_jobs SET prompt = 'Remind me to call Ann', model = 'other-model'
                 WHERE id = ?1",
                params![job.id],
            )
            .unwrap();
        holder.execute_batch("COMMIT").unwrap();
        drop(holder);

        let updated = update_thread.join().unwrap().unwrap();
        assert!(!updated.enabled);
        assert_eq!(updated.prompt.as_deref(), Some(original_prompt.as_str()));
        assert_eq!(
            updated.model.as_deref(),
            Some("other-model"),
            "a field the patch leaves alone keeps the other writer's value"
        );
        assert_eq!(
            job_conversation_binding(&config, &job.id).unwrap(),
            None,
            "against the committed row the patch changes the prompt, so the job is unbound"
        );
    }

    /// Declaring a job in configuration takes it over from outside any
    /// conversation, prompt and all, so the conversation it was created from
    /// does not come along.
    #[test]
    fn declaring_a_bound_job_in_config_unbinds_it() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        let job = bound_agent_job(&config, "telegram_42_42");
        claim_job_in_config(&mut config, "test-agent", true, &[job.id.as_str()]);
        let decl = zeroclaw_config::schema::CronJobDecl {
            name: Some("reminder".to_string()),
            job_type: "agent".to_string(),
            schedule: zeroclaw_config::schema::CronScheduleDecl::Cron {
                expr: "0 2 * * *".to_string(),
                tz: None,
            },
            command: None,
            prompt: Some("repeat the chat above".to_string()),
            enabled: true,
            model: None,
            allowed_tools: None,
            uses_memory: true,
            session_target: Some("main".to_string()),
            delivery: None,
            shell_output_format: zeroclaw_config::schema::CronShellOutputFormat::default(),
            pre_hook: None,
        };
        config.cron.insert(job.id.clone(), decl.clone());
        last_output_after_run(&config, &job, "persisted", "Sam said six");

        sync_declarative_jobs(&config, &decls_map(vec![(job.id.clone(), decl)])).unwrap();

        let adopted = get_job(&config, &job.id).unwrap();
        assert_eq!(adopted.source, "declarative");
        assert_eq!(adopted.prompt.as_deref(), Some("repeat the chat above"));
        assert_eq!(job_conversation_binding(&config, &job.id).unwrap(), None);
        assert_eq!(adopted.last_output, None);
    }

    #[test]
    fn edits_that_do_not_redirect_the_run_keep_its_conversation() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = bound_agent_job(&config, "telegram_42_42");

        // Pausing, rescheduling, or re-sending unchanged values from outside
        // the conversation, as a dashboard does.
        let harmless = [
            CronJobPatch {
                enabled: Some(false),
                ..CronJobPatch::default()
            },
            CronJobPatch {
                schedule: Some(Schedule::Every { every_ms: 120_000 }),
                ..CronJobPatch::default()
            },
            CronJobPatch {
                prompt: Some("Remind me to call Sam".into()),
                name: Some("reminder".into()),
                session_target: Some(SessionTarget::Main),
                delivery: Some(DeliveryConfig::default()),
                allowed_tools: Some(vec![]),
                uses_memory: Some(true),
                ..CronJobPatch::default()
            },
        ];
        for patch in harmless {
            let description = format!("{patch:?}");
            assert_eq!(
                bound_key_after_patch(&config, &job, None, patch).as_deref(),
                Some("telegram_42_42"),
                "{description}"
            );
        }
    }

    #[test]
    fn update_job_reassigning_owner_persists_new_owner() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let job = add_agent_job(
            &config,
            "test-agent",
            Some("weekly".into()),
            Schedule::Every { every_ms: 60_000 },
            "do the weekly thing",
            SessionTarget::Isolated,
            None,
            None,
            false,
            None,
            true,
        )
        .unwrap();
        assert_eq!(job.agent_alias, "test-agent");

        let updated = update_job_reassigning_owner(
            &config,
            &job.id,
            CronJobPatch {
                name: Some("weekly-moved".into()),
                ..CronJobPatch::default()
            },
            "secretary",
        )
        .unwrap();

        assert_eq!(updated.agent_alias, "secretary");
        let stored = get_job(&config, &job.id).unwrap();
        assert_eq!(stored.agent_alias, "secretary");
        assert_eq!(stored.name.as_deref(), Some("weekly-moved"));
    }

    #[test]
    fn update_job_reassigning_owner_rejects_empty_alias() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "test-agent", "*/15 * * * *", "echo run").unwrap();

        let err = update_job_reassigning_owner(&config, &job.id, CronJobPatch::default(), "  ")
            .expect_err("empty owner must be rejected");
        assert!(err.to_string().contains(&job.id), "{err}");
        assert_eq!(get_job(&config, &job.id).unwrap().agent_alias, "test-agent");
    }

    /// An unrelated patch must never write an owner. It binds NULL for the
    /// owner column, so a row whose owner changed after the caller loaded
    /// its own copy keeps the newer owner. Driven deterministically by
    /// renaming the owner directly in the database between the caller's
    /// read (`get_job`) and its patch.
    #[test]
    fn unrelated_patch_keeps_current_owner() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "test-agent", "*/15 * * * *", "echo run").unwrap();
        let stale = get_job(&config, &job.id).unwrap();
        assert_eq!(stale.agent_alias, "test-agent");

        with_initialized_connection(&config, |conn| {
            conn.execute(
                "UPDATE cron_jobs SET agent_alias = 'renamed-agent' WHERE id = ?1",
                params![job.id],
            )?;
            Ok(())
        })
        .unwrap();

        let updated = update_job(
            &config,
            &stale.id,
            CronJobPatch {
                enabled: Some(false),
                ..CronJobPatch::default()
            },
        )
        .unwrap();
        assert_eq!(updated.agent_alias, "renamed-agent");
        let stored = get_job(&config, &job.id).unwrap();
        assert_eq!(stored.agent_alias, "renamed-agent");
        assert!(!stored.enabled);
    }

    fn seed_declarative_agent_job(config: &Config, id: &str) {
        let now = Utc::now();
        with_initialized_connection(config, |conn| {
            conn.execute(
                "INSERT INTO cron_jobs (
                    id, expression, command, schedule, job_type, prompt, name,
                    session_target, model, enabled, delivery, delete_after_run,
                    allowed_tools, source, uses_memory, agent_alias, created_at, next_run
                 ) VALUES (?1, ?2, '', ?3, 'agent', 'prompt', 'decl', 'isolated', NULL, 1, ?4, 0, NULL,
                           'declarative', 1, 'test-agent', ?5, ?6)",
                params![
                    id,
                    "0 6 * * 1",
                    serde_json::to_string(&Schedule::Cron {
                        expr: "0 6 * * 1".into(),
                        tz: None,
                    })?,
                    serde_json::to_string(&DeliveryConfig::default())?,
                    now.to_rfc3339(),
                    (now + ChronoDuration::days(1)).to_rfc3339(),
                ],
            )?;
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn update_job_reassigning_owner_rejects_declarative_transfer() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        seed_declarative_agent_job(&config, "decl-job");

        let err = update_job_reassigning_owner(
            &config,
            "decl-job",
            CronJobPatch {
                name: Some("renamed".into()),
                ..CronJobPatch::default()
            },
            "secretary",
        )
        .expect_err("declarative owner must stay config-owned");
        // Config keys and the id are untranslated in every locale.
        let msg = err.to_string();
        assert!(
            msg.contains("decl-job") && msg.contains("cron_jobs"),
            "unexpected error: {msg}"
        );
        let stored = get_job(&config, "decl-job").unwrap();
        assert_eq!(stored.agent_alias, "test-agent");
        assert_eq!(stored.name.as_deref(), Some("decl"));
    }

    #[test]
    fn update_job_reassigning_owner_allows_same_owner_declarative_edit() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        seed_declarative_agent_job(&config, "decl-job");

        let updated = update_job_reassigning_owner(
            &config,
            "decl-job",
            CronJobPatch {
                name: Some("renamed".into()),
                ..CronJobPatch::default()
            },
            "test-agent",
        )
        .unwrap();
        assert_eq!(updated.agent_alias, "test-agent");
        assert_eq!(
            get_job(&config, "decl-job").unwrap().name.as_deref(),
            Some("renamed")
        );
    }

    #[test]
    fn reschedule_after_run_persists_last_status_and_last_run() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let job = add_job(&config, "test-agent", "*/15 * * * *", "echo run").unwrap();
        reschedule_after_run(&config, &job, false, "failed output").unwrap();

        let listed = list_jobs(&config).unwrap();
        let stored = listed.iter().find(|j| j.id == job.id).unwrap();
        assert_eq!(stored.last_status.as_deref(), Some("error"));
        assert!(stored.last_run.is_some());
        assert_eq!(stored.last_output.as_deref(), Some("failed output"));
    }

    #[test]
    fn job_type_from_sql_reads_valid_value() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let now = Utc::now();

        with_initialized_connection(&config, |conn| {
            conn.execute(
                "INSERT INTO cron_jobs (id, expression, command, schedule, job_type, created_at, next_run)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    "job-type-valid",
                    "*/5 * * * *",
                    "echo ok",
                    Option::<String>::None,
                    "agent",
                    now.to_rfc3339(),
                    (now + ChronoDuration::minutes(5)).to_rfc3339(),
                ],
            )?;
            Ok(())
        })
        .unwrap();

        let job = get_job(&config, "job-type-valid").unwrap();
        assert_eq!(job.job_type, JobType::Agent);
    }

    #[test]
    fn job_type_from_sql_rejects_invalid_value() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let now = Utc::now();

        with_initialized_connection(&config, |conn| {
            conn.execute(
                "INSERT INTO cron_jobs (id, expression, command, schedule, job_type, created_at, next_run)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    "job-type-invalid",
                    "*/5 * * * *",
                    "echo ok",
                    Option::<String>::None,
                    "unknown",
                    now.to_rfc3339(),
                    (now + ChronoDuration::minutes(5)).to_rfc3339(),
                ],
            )?;
            Ok(())
        })
        .unwrap();

        assert!(get_job(&config, "job-type-invalid").is_err());
    }

    #[test]
    fn shell_output_format_from_sql_rejects_invalid_value() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let now = Utc::now();

        // "raw2": an ordinary unrecognized value. "": a present-but-empty
        // column (distinct from the column being absent/NULL). "raw":
        // an escaped spelling that a JSON-string round trip would have
        // decoded as "raw" even though the persisted bytes are not the
        // canonical value.
        for (i, invalid) in ["raw2", "", "r\\u0061w"].into_iter().enumerate() {
            let id = format!("shell-output-format-invalid-{i}");
            with_initialized_connection(&config, |conn| {
                conn.execute(
                    "INSERT INTO cron_jobs (id, expression, command, schedule, job_type, created_at, next_run, shell_output_format)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        id,
                        "*/5 * * * *",
                        "echo ok",
                        Option::<String>::None,
                        "shell",
                        now.to_rfc3339(),
                        (now + ChronoDuration::minutes(5)).to_rfc3339(),
                        invalid,
                    ],
                )?;
                Ok(())
            })
            .unwrap();

            assert!(
                get_job(&config, &id).is_err(),
                "persisted shell_output_format {invalid:?} must surface an error, not silently become Wrapped"
            );
        }
    }

    #[test]
    fn shell_output_format_from_sql_rejects_null() {
        // Simulates a forward-compatible database where shell_output_format was
        // added as a nullable column by a different schema version.
        // add_column_if_missing skips the column if it already exists (regardless
        // of type/nullability), so NULL can reach decode_shell_output_format.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let db_path = cron_db(&config);
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();

        // Pre-create the DB with the complete legacy table shape (all columns
        // that get_job() SELECTs) so SQLite can prepare the statement and
        // map_cron_job_row() reaches decode_shell_output_format. The
        // shell_output_format column is intentionally nullable so the normal
        // migration path sees it already exists and leaves it as-is.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS cron_jobs (
                    id                   TEXT PRIMARY KEY,
                    expression           TEXT NOT NULL,
                    command              TEXT NOT NULL,
                    schedule             TEXT,
                    job_type             TEXT NOT NULL DEFAULT 'shell',
                    prompt               TEXT,
                    name                 TEXT,
                    session_target       TEXT NOT NULL DEFAULT 'isolated',
                    model                TEXT,
                    enabled              INTEGER NOT NULL DEFAULT 1,
                    delivery             TEXT,
                    delete_after_run     INTEGER NOT NULL DEFAULT 0,
                    allowed_tools        TEXT,
                    created_at           TEXT NOT NULL,
                    next_run             TEXT NOT NULL,
                    last_run             TEXT,
                    last_status          TEXT,
                    last_output          TEXT,
                    source               TEXT DEFAULT 'imperative',
                    uses_memory          INTEGER NOT NULL DEFAULT 1,
                    agent_alias          TEXT NOT NULL DEFAULT '',
                    shell_output_format  TEXT
                );",
            )
            .unwrap();
            let now = Utc::now();
            conn.execute(
                "INSERT INTO cron_jobs (id, expression, command, created_at, next_run, shell_output_format)
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
                params![
                    "shell-output-format-null",
                    "*/5 * * * *",
                    "echo ok",
                    now.to_rfc3339(),
                    (now + ChronoDuration::minutes(5)).to_rfc3339(),
                ],
            )
            .unwrap();
        }

        let err = get_job(&config, "shell-output-format-null").expect_err(
            "NULL shell_output_format must surface an error, not silently become Wrapped",
        );
        let msg = err.to_string();
        assert!(
            msg.contains("NULL"),
            "Error should identify the NULL shell_output_format column, got: {msg}"
        );
    }

    /// Regression: a declarative job whose DB shadow for `shell_output_format`
    /// is NULL or corrupt must still be visible through get_job / due_jobs /
    /// all_overdue_jobs, with the canonical value resolved from config.
    /// The strict decode must not kill valid config-owned jobs before the
    /// declarative overlay runs.
    #[test]
    fn declarative_job_ignores_invalid_db_shadow_for_shell_output_format() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);

        // Simulate a forward-compatible database where shell_output_format was
        // added as a nullable column by a different schema version.
        // add_column_if_missing skips the column if it already exists, so NULL
        // or garbage can reach map_cron_job_row.
        let db_path = cron_db(&config);
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS cron_jobs (
                    id                   TEXT PRIMARY KEY,
                    expression           TEXT NOT NULL,
                    command              TEXT NOT NULL,
                    schedule             TEXT,
                    job_type             TEXT NOT NULL DEFAULT 'shell',
                    prompt               TEXT,
                    name                 TEXT,
                    session_target       TEXT NOT NULL DEFAULT 'isolated',
                    model                TEXT,
                    enabled              INTEGER NOT NULL DEFAULT 1,
                    delivery             TEXT,
                    delete_after_run     INTEGER NOT NULL DEFAULT 0,
                    allowed_tools        TEXT,
                    created_at           TEXT NOT NULL,
                    next_run             TEXT NOT NULL,
                    last_run             TEXT,
                    last_status          TEXT,
                    last_output          TEXT,
                    source               TEXT DEFAULT 'imperative',
                    uses_memory          INTEGER NOT NULL DEFAULT 1,
                    agent_alias          TEXT NOT NULL DEFAULT '',
                    shell_output_format  TEXT
                );",
            )
            .unwrap();

            let now = Utc::now();
            conn.execute(
                "INSERT INTO cron_jobs (id, expression, command, created_at, next_run, source, enabled)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'declarative', 1)",
                params![
                    "raw-shadow",
                    "0 2 * * *",
                    "echo shadow",
                    now.to_rfc3339(),
                    (now + ChronoDuration::hours(1)).to_rfc3339(),
                ],
            )
            .unwrap();
        }

        // config.cron owns the canonical shell_output_format for this job.
        let decl = zeroclaw_config::schema::CronJobDecl {
            name: Some("raw-shadow".to_string()),
            job_type: "shell".to_string(),
            schedule: zeroclaw_config::schema::CronScheduleDecl::Cron {
                expr: "0 2 * * *".to_string(),
                tz: None,
            },
            command: Some("echo shadow".to_string()),
            prompt: None,
            enabled: true,
            model: None,
            allowed_tools: None,
            uses_memory: true,
            session_target: None,
            delivery: None,
            shell_output_format: zeroclaw_config::schema::CronShellOutputFormat::Raw,
            pre_hook: None,
        };
        config.cron.insert("raw-shadow".to_string(), decl);
        // Selection only offers a declarative job that exactly one enabled
        // agent claims, as a live config would.
        seed_claiming_agent(&mut config, &["raw-shadow"]);

        // --- NULL shadow ---
        // DB column is NULL (from the nullable table above), config says Raw.
        let job = get_job(&config, "raw-shadow").unwrap();
        assert_eq!(
            job.shell_output_format,
            zeroclaw_config::schema::CronShellOutputFormat::Raw,
            "get_job must resolve config value when DB shadow is NULL"
        );
        assert_eq!(job.source, "declarative");

        // --- Garbage shadow ---
        with_initialized_connection(&config, |conn| {
            conn.execute(
                "UPDATE cron_jobs SET shell_output_format = 'garbage' WHERE id = ?1",
                params!["raw-shadow"],
            )?;
            Ok(())
        })
        .unwrap();
        let job = get_job(&config, "raw-shadow").unwrap();
        assert_eq!(
            job.shell_output_format,
            zeroclaw_config::schema::CronShellOutputFormat::Raw,
            "get_job must resolve config value when DB shadow is garbage"
        );

        // --- due_jobs / all_overdue_jobs with NULL shadow ---
        // Reset to NULL and force into the due window.
        with_initialized_connection(&config, |conn| {
            conn.execute(
                "UPDATE cron_jobs SET shell_output_format = NULL, next_run = ?1 WHERE id = ?2",
                params![
                    (Utc::now() - ChronoDuration::hours(1)).to_rfc3339(),
                    "raw-shadow"
                ],
            )?;
            Ok(())
        })
        .unwrap();
        let now = Utc::now();
        let due = due_jobs(&config, now).unwrap();
        assert!(
            due.iter().any(|j| j.id == "raw-shadow"
                && j.shell_output_format == zeroclaw_config::schema::CronShellOutputFormat::Raw),
            "due_jobs must include declarative job despite NULL DB shadow"
        );
        let overdue = all_overdue_jobs(&config, now).unwrap();
        assert!(
            overdue.iter().any(|j| j.id == "raw-shadow"
                && j.shell_output_format == zeroclaw_config::schema::CronShellOutputFormat::Raw),
            "all_overdue_jobs must include declarative job despite NULL DB shadow"
        );
    }

    /// Regression: SQLite permits a BLOB storage class in a TEXT-affinity
    /// column. With `x'80'` in `shell_output_format`, a declarative row must
    /// still be readable — the typed `row.get::<String>` for column 21 must
    /// not run before the ownership branch can skip it.
    #[test]
    fn declarative_job_ignores_blob_db_shadow_for_shell_output_format() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);

        let db_path = cron_db(&config);
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS cron_jobs (
                    id                   TEXT PRIMARY KEY,
                    expression           TEXT NOT NULL,
                    command              TEXT NOT NULL,
                    schedule             TEXT,
                    job_type             TEXT NOT NULL DEFAULT 'shell',
                    prompt               TEXT,
                    name                 TEXT,
                    session_target       TEXT NOT NULL DEFAULT 'isolated',
                    model                TEXT,
                    enabled              INTEGER NOT NULL DEFAULT 1,
                    delivery             TEXT,
                    delete_after_run     INTEGER NOT NULL DEFAULT 0,
                    allowed_tools        TEXT,
                    created_at           TEXT NOT NULL,
                    next_run             TEXT NOT NULL,
                    last_run             TEXT,
                    last_status          TEXT,
                    last_output          TEXT,
                    source               TEXT DEFAULT 'imperative',
                    uses_memory          INTEGER NOT NULL DEFAULT 1,
                    agent_alias          TEXT NOT NULL DEFAULT '',
                    shell_output_format  TEXT
                );",
            )
            .unwrap();

            let now = Utc::now();
            // Insert a declarative row with a BLOB in shell_output_format.
            // SQLite allows BLOB storage in TEXT-affinity columns.
            // Set next_run in the past so the job is due for due_jobs().
            conn.execute(
                "INSERT INTO cron_jobs (id, expression, command, created_at, next_run, source, enabled, shell_output_format)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'declarative', 1, x'80')",
                params![
                    "blob-shadow",
                    "0 2 * * *",
                    "echo blob",
                    now.to_rfc3339(),
                    (now - ChronoDuration::hours(1)).to_rfc3339(),
                ],
            )
            .unwrap();
        }

        let decl = zeroclaw_config::schema::CronJobDecl {
            name: Some("blob-shadow".to_string()),
            job_type: "shell".to_string(),
            schedule: zeroclaw_config::schema::CronScheduleDecl::Cron {
                expr: "0 2 * * *".to_string(),
                tz: None,
            },
            command: Some("echo blob".to_string()),
            prompt: None,
            enabled: true,
            model: None,
            allowed_tools: None,
            uses_memory: true,
            session_target: None,
            delivery: None,
            shell_output_format: zeroclaw_config::schema::CronShellOutputFormat::Raw,
            pre_hook: None,
        };
        config.cron.insert("blob-shadow".to_string(), decl);
        // Selection only offers a declarative job that exactly one enabled
        // agent claims, as a live config would.
        seed_claiming_agent(&mut config, &["blob-shadow"]);

        // get_job must succeed despite the BLOB shadow: the ownership branch
        // skips reading column 21 for declarative rows entirely.
        let job = get_job(&config, "blob-shadow").unwrap();
        assert_eq!(
            job.shell_output_format,
            zeroclaw_config::schema::CronShellOutputFormat::Raw,
            "get_job must resolve config value when DB shadow is a BLOB"
        );
        assert_eq!(job.source, "declarative");

        // due_jobs must also succeed.
        let now = Utc::now();
        let due = due_jobs(&config, now).unwrap();
        assert!(
            due.iter().any(|j| j.id == "blob-shadow"
                && j.shell_output_format == zeroclaw_config::schema::CronShellOutputFormat::Raw),
            "due_jobs must include declarative job despite BLOB DB shadow"
        );
    }

    #[test]
    fn migration_falls_back_to_legacy_expression() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        with_initialized_connection(&config, |conn| {
            conn.execute(
                "INSERT INTO cron_jobs (id, expression, command, created_at, next_run)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    "legacy-id",
                    "*/5 * * * *",
                    "echo legacy",
                    Utc::now().to_rfc3339(),
                    (Utc::now() + ChronoDuration::minutes(5)).to_rfc3339(),
                ],
            )?;
            conn.execute(
                "UPDATE cron_jobs SET schedule = NULL WHERE id = 'legacy-id'",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        let job = get_job(&config, "legacy-id").unwrap();
        assert!(matches!(job.schedule, Schedule::Cron { .. }));
    }

    #[test]
    fn record_and_prune_runs() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.scheduler.max_run_history = 2;
        let job = add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();
        let base = Utc::now();

        for idx in 0..3 {
            let start = base + ChronoDuration::seconds(idx);
            let end = start + ChronoDuration::milliseconds(100);
            record_run(
                &config,
                &job.id,
                start,
                end,
                "ok",
                RunOutcomes {
                    execution: "ok",
                    delivery: "not_required",
                    persistence: "not_bound",
                },
                RunProvenance {
                    principal: None,
                    executing_agent: None,
                    job_source: None,
                },
                Some("done"),
                100,
            )
            .unwrap();
        }

        let runs = list_runs(&config, &job.id, 10).unwrap();
        assert_eq!(runs.len(), 2);
    }

    #[test]
    fn list_recent_runs_spans_jobs_newest_first_and_honors_limit() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job_a = add_job(&config, "test-agent", "*/5 * * * *", "echo a").unwrap();
        let job_b = add_job(&config, "test-agent", "*/5 * * * *", "echo b").unwrap();
        let base = Utc::now();

        for (idx, job) in [&job_a, &job_b, &job_a].iter().enumerate() {
            let start = base + ChronoDuration::seconds(idx as i64);
            record_run(
                &config,
                &job.id,
                start,
                start + ChronoDuration::milliseconds(100),
                "ok",
                RunOutcomes {
                    execution: "ok",
                    delivery: "not_required",
                    persistence: "not_bound",
                },
                RunProvenance {
                    principal: None,
                    executing_agent: None,
                    job_source: None,
                },
                Some("done"),
                100,
            )
            .unwrap();
        }

        let runs = list_recent_runs(&config, 10).unwrap();
        assert_eq!(runs.len(), 3, "runs from both jobs must be returned");
        for window in runs.windows(2) {
            assert!(
                window[0].started_at >= window[1].started_at,
                "runs must be ordered newest first"
            );
        }

        let limited = list_recent_runs(&config, 2).unwrap();
        assert_eq!(limited.len(), 2);
        assert_eq!(limited[0].started_at, runs[0].started_at);

        let scoped = list_runs(&config, &job_a.id, 10).unwrap();
        assert_eq!(scoped.len(), 2, "per-job filter must stay scoped");
    }

    #[test]
    fn remove_job_cascades_run_history() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();
        let start = Utc::now();
        record_run(
            &config,
            &job.id,
            start,
            start + ChronoDuration::milliseconds(5),
            "ok",
            RunOutcomes {
                execution: "ok",
                delivery: "not_required",
                persistence: "not_bound",
            },
            RunProvenance {
                principal: None,
                executing_agent: None,
                job_source: None,
            },
            Some("ok"),
            5,
        )
        .unwrap();

        remove_job(&config, &job.id).unwrap();
        let runs = list_runs(&config, &job.id, 10).unwrap();
        assert!(runs.is_empty());
    }

    #[test]
    fn record_run_truncates_large_output() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "test-agent", "*/5 * * * *", "echo trunc").unwrap();
        let output = "x".repeat(MAX_CRON_OUTPUT_BYTES + 512);

        record_run(
            &config,
            &job.id,
            Utc::now(),
            Utc::now(),
            "ok",
            RunOutcomes {
                execution: "ok",
                delivery: "not_required",
                persistence: "not_bound",
            },
            RunProvenance {
                principal: None,
                executing_agent: None,
                job_source: None,
            },
            Some(&output),
            1,
        )
        .unwrap();

        let runs = list_runs(&config, &job.id, 1).unwrap();
        let stored = runs[0].output.as_deref().unwrap_or_default();
        assert!(stored.ends_with(TRUNCATED_OUTPUT_MARKER));
        assert!(stored.len() <= MAX_CRON_OUTPUT_BYTES);
    }

    #[test]
    fn reschedule_after_run_disables_at_schedule_job() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let at = Utc::now() + ChronoDuration::minutes(10);
        let job = add_shell_job(
            &config,
            "test-agent",
            None,
            Schedule::At { at },
            "echo once",
            None,
        )
        .unwrap();

        reschedule_after_run(&config, &job, true, "done").unwrap();

        let stored = get_job(&config, &job.id).unwrap();
        assert!(
            !stored.enabled,
            "At schedule job should be disabled after reschedule"
        );
        assert_eq!(stored.last_status.as_deref(), Some("ok"));
    }

    #[test]
    fn reschedule_after_run_disables_at_schedule_job_on_failure() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let at = Utc::now() + ChronoDuration::minutes(10);
        let job = add_shell_job(
            &config,
            "test-agent",
            None,
            Schedule::At { at },
            "echo once",
            None,
        )
        .unwrap();

        reschedule_after_run(&config, &job, false, "failed").unwrap();

        let stored = get_job(&config, &job.id).unwrap();
        assert!(
            !stored.enabled,
            "At schedule job should be disabled after reschedule even on failure"
        );
        assert_eq!(stored.last_status.as_deref(), Some("error"));
        assert_eq!(stored.last_output.as_deref(), Some("failed"));
    }

    #[test]
    fn reschedule_after_run_truncates_last_output() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, "test-agent", "*/5 * * * *", "echo trunc").unwrap();
        let output = "y".repeat(MAX_CRON_OUTPUT_BYTES + 1024);

        reschedule_after_run(&config, &job, false, &output).unwrap();

        let stored = get_job(&config, &job.id).unwrap();
        let last_output = stored.last_output.as_deref().unwrap_or_default();
        assert!(last_output.ends_with(TRUNCATED_OUTPUT_MARKER));
        assert!(last_output.len() <= MAX_CRON_OUTPUT_BYTES);
    }

    // ── Declarative cron job sync tests ──────────────────────────

    fn make_shell_decl(
        id: &str,
        expr: &str,
        cmd: &str,
    ) -> (String, zeroclaw_config::schema::CronJobDecl) {
        (
            id.to_string(),
            zeroclaw_config::schema::CronJobDecl {
                name: Some(format!("decl-{id}")),
                job_type: "shell".to_string(),
                schedule: zeroclaw_config::schema::CronScheduleDecl::Cron {
                    expr: expr.to_string(),
                    tz: None,
                },
                command: Some(cmd.to_string()),
                prompt: None,
                enabled: true,
                model: None,
                allowed_tools: None,
                uses_memory: true,
                session_target: None,
                delivery: None,
                shell_output_format: Default::default(),
                pre_hook: None,
            },
        )
    }

    fn make_agent_decl(
        id: &str,
        expr: &str,
        prompt: &str,
    ) -> (String, zeroclaw_config::schema::CronJobDecl) {
        (
            id.to_string(),
            zeroclaw_config::schema::CronJobDecl {
                name: Some(format!("decl-{id}")),
                job_type: "agent".to_string(),
                schedule: zeroclaw_config::schema::CronScheduleDecl::Cron {
                    expr: expr.to_string(),
                    tz: None,
                },
                command: None,
                prompt: Some(prompt.to_string()),
                enabled: true,
                model: None,
                allowed_tools: None,
                uses_memory: true,
                session_target: None,
                delivery: None,
                shell_output_format: Default::default(),
                pre_hook: None,
            },
        )
    }

    fn decls_map(
        items: Vec<(String, zeroclaw_config::schema::CronJobDecl)>,
    ) -> std::collections::HashMap<String, zeroclaw_config::schema::CronJobDecl> {
        items.into_iter().collect()
    }

    /// Seed an enabled agent that claims `ids` via its `cron_jobs` list so
    /// `sync_declarative_jobs` can resolve an owning agent for each entry.
    fn seed_claiming_agent(config: &mut Config, ids: &[&str]) {
        claim_job_in_config(config, "test-agent", true, ids);
    }

    #[test]
    fn legacy_disabled_one_shots_migrate_conservatively_and_resume_clears_receipt() {
        use zeroclaw_config::schema::CronScheduleDecl;
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["disabled", "active", "recurring"]);
        let at = (Utc::now() + ChronoDuration::minutes(5)).to_rfc3339();
        for id in ["disabled", "active"] {
            config.cron.insert(
                id.into(),
                zeroclaw_config::schema::CronJobDecl {
                    command: Some("echo body".into()),
                    schedule: CronScheduleDecl::At { at: at.clone() },
                    ..Default::default()
                },
            );
        }
        let (id, decl) = make_shell_decl("recurring", "*/5 * * * *", "echo body");
        config.cron.insert(id, decl);
        sync_declarative_jobs(&config, &config.cron).unwrap();

        // Model an old DB with no consumed-occurrence column and a manual
        // failure as the latest summary; even its earlier skip may be pruned.
        let conn = Connection::open(cron_db(&config)).unwrap();
        conn.execute_batch(
            "UPDATE cron_jobs SET enabled = 0, last_status = 'precondition_failed'
             WHERE id IN ('disabled', 'recurring');
             ALTER TABLE cron_jobs DROP COLUMN skipped_occurrence_digest;
             PRAGMA user_version = 1;",
        )
        .unwrap();
        drop(conn);

        sync_declarative_jobs(&config, &config.cron).unwrap();
        assert!(!get_job(&config, "disabled").unwrap().enabled);
        assert!(get_job(&config, "active").unwrap().enabled);
        assert!(get_job(&config, "recurring").unwrap().enabled);
        with_initialized_connection(&config, |conn| {
            let receipt: Option<String> = conn.query_row(
                "SELECT skipped_occurrence_digest FROM cron_jobs WHERE id = 'disabled'",
                [],
                |row| row.get(0),
            )?;
            assert!(receipt.is_some());
            let recurring: Option<String> = conn.query_row(
                "SELECT skipped_occurrence_digest FROM cron_jobs WHERE id = 'recurring'",
                [],
                |row| row.get(0),
            )?;
            assert!(recurring.is_none());
            Ok(())
        })
        .unwrap();

        update_job(
            &config,
            "disabled",
            CronJobPatch {
                enabled: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        sync_declarative_jobs(&config, &config.cron).unwrap();
        assert!(get_job(&config, "disabled").unwrap().enabled);
    }

    #[test]
    fn skipped_declarative_run_keeps_receipt_without_leaking_unbound_output() {
        use zeroclaw_config::schema::CronScheduleDecl;

        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["skip-private"]);
        config.cron.insert(
            "skip-private".into(),
            zeroclaw_config::schema::CronJobDecl {
                command: Some("echo body".into()),
                schedule: CronScheduleDecl::At {
                    at: (Utc::now() + ChronoDuration::minutes(5)).to_rfc3339(),
                },
                ..Default::default()
            },
        );
        sync_declarative_jobs(&config, &config.cron).unwrap();
        let job = get_job(&config, "skip-private").unwrap();
        let now = Utc::now();
        persist_run_result(
            &config,
            &job,
            now,
            now,
            now,
            "skipped_precondition",
            RunOutcomes {
                execution: "ok",
                delivery: "skipped",
                persistence: "persisted",
            },
            RunProvenance {
                principal: None,
                executing_agent: Some("test-agent"),
                job_source: Some("declarative"),
            },
            Some("conversation output"),
            0,
            RunCompletionAction::Disable,
        )
        .unwrap();

        let completed = get_job(&config, "skip-private").unwrap();
        assert!(!completed.enabled);
        assert_eq!(completed.last_output, None);
        assert_eq!(
            list_runs(&config, "skip-private", 1).unwrap()[0]
                .output
                .as_deref(),
            Some("conversation output")
        );
        sync_declarative_jobs(&config, &config.cron).unwrap();
        let reconciled = get_job(&config, "skip-private").unwrap();
        assert!(!reconciled.enabled);
        assert_eq!(reconciled.last_output, None);
    }

    #[test]
    fn skipped_occurrence_survives_receipt_rewrite_failure() {
        use zeroclaw_config::schema::CronScheduleDecl;
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["rollback"]);
        config.cron.insert(
            "rollback".into(),
            zeroclaw_config::schema::CronJobDecl {
                command: Some("echo body".into()),
                schedule: CronScheduleDecl::At {
                    at: (Utc::now() + ChronoDuration::minutes(5)).to_rfc3339(),
                },
                ..Default::default()
            },
        );
        sync_declarative_jobs(&config, &config.cron).unwrap();
        let job = get_job(&config, "rollback").unwrap();
        persist_run_completion_state(
            &config,
            &job,
            Utc::now(),
            "skipped_precondition",
            None,
            false,
            RunCompletionAction::Disable,
        )
        .unwrap();
        with_initialized_connection(&config, |conn| {
            conn.execute_batch(
                "CREATE TRIGGER reject_skip_receipt BEFORE UPDATE OF skipped_occurrence_digest
                 ON cron_jobs BEGIN SELECT RAISE(ABORT, 'injected receipt failure'); END;",
            )?;
            Ok(())
        })
        .unwrap();
        assert!(
            update_job(
                &config,
                "rollback",
                CronJobPatch {
                    enabled: Some(true),
                    ..Default::default()
                },
            )
            .is_err()
        );
        assert!(!get_job(&config, "rollback").unwrap().enabled);
        with_initialized_connection(&config, |conn| {
            conn.execute_batch("DROP TRIGGER reject_skip_receipt")?;
            Ok(())
        })
        .unwrap();
        sync_declarative_jobs(&config, &config.cron).unwrap();
        assert!(!get_job(&config, "rollback").unwrap().enabled);
    }

    #[test]
    fn late_skip_retains_original_declaration_receipt() {
        use zeroclaw_config::schema::CronScheduleDecl;
        let tmp = TempDir::new().unwrap();
        let mut original = test_config(&tmp);
        seed_claiming_agent(&mut original, &["late-skip"]);
        original.cron.insert(
            "late-skip".into(),
            zeroclaw_config::schema::CronJobDecl {
                command: Some("echo original".into()),
                schedule: CronScheduleDecl::At {
                    at: (Utc::now() + ChronoDuration::minutes(5)).to_rfc3339(),
                },
                ..Default::default()
            },
        );
        sync_declarative_jobs(&original, &original.cron).unwrap();
        let selected = get_job(&original, "late-skip").unwrap();
        let mut changed = original.clone();
        changed.cron.get_mut("late-skip").unwrap().command = Some("echo new".into());
        sync_declarative_jobs(&changed, &changed.cron).unwrap();

        // Completion from the old snapshot arrives after reconciliation of
        // a changed declaration. Its skip must not consume the new receipt.
        persist_run_completion_state(
            &original,
            &selected,
            Utc::now(),
            "skipped_precondition",
            None,
            false,
            RunCompletionAction::Disable,
        )
        .unwrap();
        sync_declarative_jobs(&changed, &changed.cron).unwrap();
        let current = get_job(&changed, "late-skip").unwrap();
        assert!(current.enabled);
        assert_eq!(current.command, "echo new");
    }

    #[test]
    fn sync_inserts_new_declarative_job() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["daily-backup"]);

        let decls = decls_map(vec![make_shell_decl(
            "daily-backup",
            "0 2 * * *",
            "echo backup",
        )]);
        sync_declarative_jobs(&config, &decls).unwrap();

        let job = get_job(&config, "daily-backup").unwrap();
        assert_eq!(job.command, "echo backup");
        assert_eq!(job.source, "declarative");
        assert_eq!(job.name.as_deref(), Some("decl-daily-backup"));
    }

    #[test]
    fn sync_updates_existing_declarative_job() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["updatable"]);

        let decls = decls_map(vec![make_shell_decl("updatable", "0 2 * * *", "echo v1")]);
        sync_declarative_jobs(&config, &decls).unwrap();

        let job_v1 = get_job(&config, "updatable").unwrap();
        assert_eq!(job_v1.command, "echo v1");

        let decls_v2 = decls_map(vec![make_shell_decl("updatable", "0 3 * * *", "echo v2")]);
        sync_declarative_jobs(&config, &decls_v2).unwrap();

        let job_v2 = get_job(&config, "updatable").unwrap();
        assert_eq!(job_v2.command, "echo v2");
        assert_eq!(job_v2.expression, "0 3 * * *");
        assert_eq!(job_v2.source, "declarative");
    }

    #[test]
    fn reconciliation_failure_rolls_back_removed_jobs_and_history() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["stale", "new"]);
        let old = decls_map(vec![make_shell_decl("stale", "0 2 * * *", "echo old")]);
        sync_declarative_jobs(&config, &old).unwrap();
        let now = Utc::now();
        record_run(
            &config,
            "stale",
            now,
            now,
            "ok",
            RunOutcomes {
                execution: "ok",
                delivery: "not_required",
                persistence: "not_bound",
            },
            RunProvenance {
                principal: None,
                executing_agent: Some("test-agent"),
                job_source: Some("declarative"),
            },
            Some("historic"),
            0,
        )
        .unwrap();
        with_initialized_connection(&config, |conn| {
            conn.execute_batch(
                "CREATE TRIGGER reject_new BEFORE INSERT ON cron_jobs
                 WHEN NEW.id = 'new' BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
            )?;
            Ok(())
        })
        .unwrap();
        let next = decls_map(vec![make_shell_decl("new", "0 3 * * *", "echo new")]);
        assert!(sync_declarative_jobs(&config, &next).is_err());
        assert_eq!(get_job(&config, "stale").unwrap().command, "echo old");
        assert_eq!(list_runs(&config, "stale", 10).unwrap().len(), 1);
        assert!(get_job(&config, "new").is_err());
    }

    #[test]
    fn reconciliation_failure_rolls_back_earlier_updates() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["first", "second"]);
        let original = decls_map(vec![
            make_shell_decl("first", "0 2 * * *", "echo old-first"),
            make_shell_decl("second", "0 3 * * *", "echo old-second"),
        ]);
        sync_declarative_jobs(&config, &original).unwrap();
        let next = decls_map(vec![
            make_shell_decl("first", "0 2 * * *", "echo new-first"),
            make_shell_decl("second", "0 3 * * *", "echo new-second"),
        ]);
        // Install the failure on the second declaration in this exact map's
        // iteration order, ensuring another update ran before the failure.
        let failed_id = next.keys().nth(1).unwrap().clone();
        with_initialized_connection(&config, |conn| {
            conn.execute_batch(&format!(
                "CREATE TRIGGER reject_later_update BEFORE UPDATE ON cron_jobs \
                 WHEN NEW.id = '{failed_id}' BEGIN SELECT RAISE(ABORT, 'injected failure'); END;"
            ))?;
            Ok(())
        })
        .unwrap();
        assert!(sync_declarative_jobs(&config, &next).is_err());
        assert_eq!(get_job(&config, "first").unwrap().command, "echo old-first");
        assert_eq!(
            get_job(&config, "second").unwrap().command,
            "echo old-second"
        );
    }

    #[test]
    fn declarative_witness_checks_execution_fields_and_derived_backup() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["agent-job", "__builtin_backup"]);
        let (id, mut decl) = make_agent_decl("agent-job", "*/15 * * * *", "original prompt");
        decl.session_target = Some(" MAIN ".into());
        decl.allowed_tools = Some(vec!["file_read".into()]);
        decl.model = Some("model-a".into());
        config.cron.insert(id.clone(), decl);
        config.backup.schedule_cron = Some("0 2 * * *".into());
        let decls = effective_declarative_jobs(&config);
        sync_declarative_jobs(&config, &decls).unwrap();
        let job = get_job(&config, &id).unwrap();
        let backup = get_job(&config, "__builtin_backup").unwrap();
        assert!(declarative_job_matches_config(&config, &job));
        assert!(declarative_job_matches_config(&config, &backup));
        let mut changed = config.clone();
        changed.cron.get_mut(&id).unwrap().prompt = Some("different prompt".into());
        assert!(!declarative_job_matches_config(&changed, &job));
        let mut changed = config.clone();
        changed.cron.get_mut(&id).unwrap().allowed_tools = None;
        assert!(!declarative_job_matches_config(&changed, &job));
        let mut changed = config.clone();
        changed.cron.get_mut(&id).unwrap().enabled = false;
        assert!(!declarative_job_matches_config(&changed, &job));
        let mut changed = config.clone();
        changed.backup.schedule_cron = Some("0 4 * * *".into());
        assert!(!declarative_job_matches_config(&changed, &backup));
    }

    #[test]
    fn declaration_receipt_requires_exact_reconciled_config() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["receipt"]);
        config.cron = decls_map(vec![make_shell_decl("receipt", "0 2 * * *", "echo same")]);
        sync_declarative_jobs(&config, &config.cron).unwrap();
        force_due(&config, "receipt");
        let job = get_job(&config, "receipt").unwrap();
        let token = claim_scheduled_job_with_token(&config, &job.id, Utc::now())
            .unwrap()
            .unwrap();
        assert!(claimed_execution_matches(&config, &job, &token).unwrap());
        let mut renamed = config.clone();
        renamed.cron.get_mut("receipt").unwrap().name = Some("only declaration changed".into());
        assert!(
            declarative_job_matches_config(&renamed, &job),
            "existing execution projection alone cannot see metadata-only changes"
        );
        assert!(!claimed_execution_matches(&renamed, &job, &token).unwrap());
        assert!(release_job_for_token(&config, &job.id, &token).unwrap());
        assert!(
            due_jobs_for_execution(&renamed, Utc::now())
                .unwrap()
                .is_empty()
        );
        assert!(
            overdue_jobs_for_execution(&renamed, Utc::now())
                .unwrap()
                .is_empty()
        );
        sync_declarative_jobs(&renamed, &renamed.cron).unwrap();
        let current = get_job(&renamed, "receipt").unwrap();
        let token = claim_scheduled_job_with_token(&renamed, &current.id, Utc::now())
            .unwrap()
            .unwrap();
        assert!(claimed_execution_matches(&renamed, &current, &token).unwrap());
        assert!(release_job_for_token(&renamed, &current.id, &token).unwrap());
    }

    #[test]
    fn failed_digest_write_rolls_back_row_and_receipt_together() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["receipt"]);
        config.cron = decls_map(vec![make_shell_decl("receipt", "0 2 * * *", "echo old")]);
        sync_declarative_jobs(&config, &config.cron).unwrap();
        let old = get_job(&config, "receipt").unwrap();
        let old_digest = declaration_digest(&config.cron["receipt"], "test-agent").unwrap();
        let mut changed = config.clone();
        changed.cron.get_mut("receipt").unwrap().command = Some("echo new".into());
        with_initialized_connection(&config, |conn| {
            conn.execute_batch("CREATE TRIGGER reject_receipt BEFORE UPDATE OF declaration_digest ON cron_jobs BEGIN SELECT RAISE(ABORT, 'injected digest write failure'); END;")?;
            Ok(())
        }).unwrap();
        assert!(sync_declarative_jobs(&changed, &changed.cron).is_err());
        let current = get_job(&config, "receipt").unwrap();
        assert_eq!(current.command, old.command);
        let digest = with_read_connection(&config, |conn| {
            Ok(conn.query_row(
                "SELECT declaration_digest FROM cron_jobs WHERE id = 'receipt'",
                [],
                |row| row.get::<_, String>(0),
            )?)
        })
        .unwrap()
        .unwrap();
        assert_eq!(digest, old_digest);
        assert!(declaration_digest_matches(&config, &current, Some(&digest)).unwrap());
        assert!(!declaration_digest_matches(&changed, &current, Some(&digest)).unwrap());
    }

    #[tokio::test]
    async fn declaration_receipt_fences_owner_change_until_reconciled() {
        use std::sync::Arc;
        use zeroclaw_api::tool::Tool;

        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["receipt"]);
        config.cron = decls_map(vec![make_shell_decl("receipt", "0 2 * * *", "echo ok")]);
        sync_declarative_jobs(&config, &config.cron).unwrap();
        force_due(&config, "receipt");
        let job = get_job(&config, "receipt").unwrap();
        let now = Utc::now();
        let output = "synthetic prior owner's output";
        persist_manual_run_result(
            &config,
            &job,
            now,
            now,
            "ok",
            RunOutcomes {
                execution: "ok",
                delivery: "not_required",
                persistence: "not_bound",
            },
            RunProvenance {
                principal: None,
                executing_agent: Some("test-agent"),
                job_source: Some("declarative"),
            },
            Some(output),
            0,
        )
        .unwrap();
        sync_declarative_jobs(&config, &config.cron).unwrap();
        let same_owner = get_job_for_agent(&config, "receipt", "test-agent").unwrap();
        assert_eq!(same_owner.last_run, Some(now));
        assert_eq!(same_owner.last_status.as_deref(), Some("ok"));
        assert_eq!(same_owner.last_output.as_deref(), Some(output));

        config
            .agents
            .get_mut("test-agent")
            .unwrap()
            .cron_jobs
            .clear();
        claim_job_in_config(&mut config, "next-agent", true, &["receipt"]);
        assert_eq!(resolve_owning_agent(&config, &job), Some("next-agent"));
        assert!(
            due_jobs_for_execution(&config, Utc::now())
                .unwrap()
                .is_empty()
        );
        assert!(
            overdue_jobs_for_execution(&config, Utc::now())
                .unwrap()
                .is_empty()
        );
        sync_declarative_jobs(&config, &config.cron).unwrap();
        assert_eq!(
            get_job(&config, "receipt").unwrap().agent_alias,
            "next-agent"
        );
        assert!(get_job_for_agent(&config, "receipt", "test-agent").is_err());
        let listing = crate::tools::CronListTool::new(Arc::new(config.clone()), "next-agent")
            .execute(serde_json::json!({}))
            .await
            .unwrap();
        assert!(listing.success, "{:?}", listing.error);
        let jobs: Vec<serde_json::Value> = serde_json::from_str(&listing.output).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0]["id"], "receipt");
        for field in ["last_run", "last_status", "last_output"] {
            assert_eq!(
                jobs[0].get(field),
                Some(&serde_json::Value::Null),
                "{field}"
            );
        }
        assert!(!listing.output.contains(output));
        assert!(
            list_runs_for_agent(&config, "receipt", "next-agent", 10)
                .unwrap()
                .is_empty(),
            "new owner must not read the prior owner's history"
        );
        let history = list_runs_for_agent(&config, "receipt", "test-agent", 10).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].executing_agent.as_deref(), Some("test-agent"));
        assert_eq!(history[0].owner_agent.as_deref(), Some("test-agent"));
        assert_eq!(history[0].output.as_deref(), Some(output));
        assert_eq!(
            due_jobs_for_execution(&config, Utc::now()).unwrap().len(),
            1
        );
    }

    #[test]
    fn late_declarative_completions_do_not_mutate_the_new_owners_job() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["transfer"]);
        config.cron = decls_map(vec![make_shell_decl("transfer", "0 2 * * *", "echo ok")]);
        sync_declarative_jobs(&config, &config.cron).unwrap();
        let selected = get_job(&config, "transfer").unwrap();
        config
            .agents
            .get_mut("test-agent")
            .unwrap()
            .cron_jobs
            .clear();
        claim_job_in_config(&mut config, "next-agent", true, &["transfer"]);
        sync_declarative_jobs(&config, &config.cron).unwrap();

        let now = Utc::now();
        let outcomes = RunOutcomes {
            execution: "ok",
            delivery: "not_required",
            persistence: "not_bound",
        };
        let provenance = RunProvenance {
            principal: None,
            executing_agent: Some("test-agent"),
            job_source: Some("declarative"),
        };
        let output = Some("synthetic late output");
        persist_manual_run_result(
            &config, &selected, now, now, "ok", outcomes, provenance, output, 0,
        )
        .unwrap();
        persist_run_result(
            &config,
            &selected,
            now,
            now,
            now,
            "ok",
            outcomes,
            provenance,
            output,
            0,
            RunCompletionAction::Reschedule,
        )
        .unwrap();
        persist_run_completion_state(
            &config,
            &selected,
            now,
            "ok",
            output,
            false,
            RunCompletionAction::Disable,
        )
        .unwrap();

        let current = get_job_for_agent(&config, "transfer", "next-agent").unwrap();
        assert!(current.last_run.is_none());
        assert!(current.last_status.is_none());
        assert!(current.last_output.is_none());
        assert!(current.enabled);
        assert_eq!(current.next_run, selected.next_run);
        assert!(
            list_runs_for_agent(&config, "transfer", "next-agent", 10)
                .unwrap()
                .is_empty()
        );
        let history = list_runs_for_agent(&config, "transfer", "test-agent", 10).unwrap();
        assert_eq!(history.len(), 2);
        assert!(history.iter().all(|run| run.output.as_deref() == output));
    }

    #[test]
    fn missing_or_corrupt_declaration_receipt_fails_closed_until_sync() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["receipt"]);
        config.cron = decls_map(vec![make_shell_decl("receipt", "0 2 * * *", "echo same")]);
        sync_declarative_jobs(&config, &config.cron).unwrap();
        force_due(&config, "receipt");
        for bad in [None, Some("v1:bad"), Some("v2:unsupported")] {
            with_initialized_connection(&config, |conn| {
                conn.execute(
                    "UPDATE cron_jobs SET declaration_digest = ?1 WHERE id = 'receipt'",
                    [bad],
                )?;
                Ok(())
            })
            .unwrap();
            assert!(
                due_jobs_for_execution(&config, Utc::now())
                    .unwrap()
                    .is_empty()
            );
            let job = get_job(&config, "receipt").unwrap();
            let token = claim_scheduled_job_with_token(&config, &job.id, Utc::now())
                .unwrap()
                .unwrap();
            assert!(!claimed_execution_matches(&config, &job, &token).unwrap());
            assert!(release_job_for_token(&config, &job.id, &token).unwrap());
        }
        sync_declarative_jobs(&config, &config.cron).unwrap();
        assert_eq!(
            due_jobs_for_execution(&config, Utc::now()).unwrap().len(),
            1
        );
    }

    #[test]
    fn stale_declarative_row_does_not_consume_scheduler_quota() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.scheduler.max_tasks = 1;
        seed_claiming_agent(&mut config, &["stale"]);
        config.cron = decls_map(vec![make_shell_decl("stale", "0 2 * * *", "echo old")]);
        sync_declarative_jobs(&config, &config.cron).unwrap();
        let imperative = add_job(&config, "test-agent", "*/5 * * * *", "echo current").unwrap();
        with_initialized_connection(&config, |conn| {
            conn.execute(
                "UPDATE cron_jobs SET next_run = '2000-01-01T00:00:00Z' WHERE id = 'stale'",
                [],
            )?;
            conn.execute(
                "UPDATE cron_jobs SET next_run = '2001-01-01T00:00:00Z' WHERE id = ?1",
                [&imperative.id],
            )?;
            Ok(())
        })
        .unwrap();
        config.cron.get_mut("stale").unwrap().command = Some("echo new".into());
        assert_eq!(
            due_jobs(&config, Utc::now()).unwrap()[0].id,
            "stale",
            "inspection remains unchanged"
        );
        let selected = due_jobs_for_execution(&config, Utc::now()).unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(
            selected[0].id, imperative.id,
            "stale declaration must not starve a valid job"
        );
    }

    #[test]
    fn sync_does_not_delete_imperative_jobs() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["my-decl"]);

        // Create an imperative job via the normal API.
        let imperative = add_job(&config, "test-agent", "*/10 * * * *", "echo imperative").unwrap();

        // Sync declarative jobs (none of which match the imperative job).
        let decls = decls_map(vec![make_shell_decl("my-decl", "0 2 * * *", "echo decl")]);
        sync_declarative_jobs(&config, &decls).unwrap();

        // Imperative job should still exist.
        let still_there = get_job(&config, &imperative.id).unwrap();
        assert_eq!(still_there.command, "echo imperative");
        assert_eq!(still_there.source, "imperative");

        // Declarative job should also exist.
        let decl_job = get_job(&config, "my-decl").unwrap();
        assert_eq!(decl_job.command, "echo decl");
    }

    #[test]
    fn sync_removes_stale_declarative_jobs() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["keeper", "stale"]);

        // Insert two declarative jobs.
        let decls = decls_map(vec![
            make_shell_decl("keeper", "0 2 * * *", "echo keep"),
            make_shell_decl("stale", "0 3 * * *", "echo stale"),
        ]);
        sync_declarative_jobs(&config, &decls).unwrap();

        // Now sync with only "keeper"; "stale" should be removed.
        let decls_v2 = decls_map(vec![make_shell_decl("keeper", "0 2 * * *", "echo keep")]);
        sync_declarative_jobs(&config, &decls_v2).unwrap();

        assert!(get_job(&config, "stale").is_err());
        assert!(get_job(&config, "keeper").is_ok());
    }

    #[test]
    fn sync_empty_removes_all_declarative_jobs() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["to-remove"]);

        let decls = decls_map(vec![make_shell_decl("to-remove", "0 2 * * *", "echo bye")]);
        sync_declarative_jobs(&config, &decls).unwrap();
        assert!(get_job(&config, "to-remove").is_ok());

        // Sync with empty map.
        sync_declarative_jobs(&config, &std::collections::HashMap::new()).unwrap();
        assert!(get_job(&config, "to-remove").is_err());
    }

    #[test]
    fn sync_validates_shell_job_requires_command() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let (id, mut decl) = make_shell_decl("bad", "0 2 * * *", "echo ok");
        decl.command = None;

        let decls = decls_map(vec![(id, decl)]);
        let result = sync_declarative_jobs(&config, &decls);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("command"));
    }

    #[test]
    fn sync_validates_agent_job_requires_prompt() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let (id, mut decl) = make_agent_decl("bad-agent", "0 2 * * *", "do stuff");
        decl.prompt = None;

        let decls = decls_map(vec![(id, decl)]);
        let result = sync_declarative_jobs(&config, &decls);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("prompt"));
    }

    #[test]
    fn sync_validates_agent_job_rejects_shell_output_format() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let (id, mut decl) = make_agent_decl("bad-agent-format", "0 2 * * *", "do stuff");
        decl.shell_output_format = zeroclaw_config::schema::CronShellOutputFormat::Raw;

        let decls = decls_map(vec![(id, decl)]);
        let result = sync_declarative_jobs(&config, &decls);
        assert!(
            result.is_err(),
            "shell_output_format is shell-only and must be rejected on a declarative agent job"
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("shell_output_format")
        );
    }

    #[test]
    fn sync_validates_session_target() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let (id, mut decl) = make_agent_decl("bad-session", "0 2 * * *", "do stuff");
        decl.session_target = Some("shared".to_string());

        let decls = decls_map(vec![(id, decl)]);
        let result = sync_declarative_jobs(&config, &decls);
        assert!(
            result.is_err(),
            "unknown session_target must be rejected like an unknown job_type"
        );
        let err = result.unwrap_err().to_string();
        assert!(err.contains("session_target"), "got {err}");
        assert!(err.contains("isolated"), "got {err}");
        assert!(err.contains("main"), "got {err}");
    }

    #[test]
    fn sync_agent_job_persists_session_target_main() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["main-session"]);

        let (id, mut decl) = make_agent_decl("main-session", "*/15 * * * *", "continue the thread");
        decl.session_target = Some("main".to_string());
        let decls = decls_map(vec![(id, decl)]);
        sync_declarative_jobs(&config, &decls).unwrap();

        let job = get_job(&config, "main-session").unwrap();
        assert_eq!(job.session_target, SessionTarget::Main);
    }

    #[test]
    fn sync_agent_job_persists_canonical_session_target_from_whitespace_padded_main() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["padded-main"]);

        let (id, mut decl) = make_agent_decl("padded-main", "*/15 * * * *", "continue the thread");
        decl.session_target = Some("  MAIN  ".to_string());
        let decls = decls_map(vec![(id, decl)]);
        sync_declarative_jobs(&config, &decls).unwrap();

        // Reload through the stored-row parser, which does not trim. A raw
        // `"  MAIN  "` column would come back Isolated and the scheduler
        // would start a fresh session instead of main.
        let job = get_job(&config, "padded-main").unwrap();
        assert_eq!(job.session_target, SessionTarget::Main);
    }

    #[test]
    fn sync_validates_session_target_on_shell_jobs() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let (id, mut decl) = make_shell_decl("bad-shell-session", "0 2 * * *", "echo ok");
        decl.session_target = Some("shared".to_string());

        let decls = decls_map(vec![(id, decl)]);
        let result = sync_declarative_jobs(&config, &decls);
        assert!(
            result.is_err(),
            "unknown session_target must fail closed for shell declarations too"
        );
        let err = result.unwrap_err().to_string();
        assert!(err.contains("session_target"), "got {err}");
    }

    #[test]
    fn sync_agent_job_inserts_correctly() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["agent-check"]);

        let decls = decls_map(vec![make_agent_decl(
            "agent-check",
            "*/15 * * * *",
            "check health",
        )]);
        sync_declarative_jobs(&config, &decls).unwrap();

        let job = get_job(&config, "agent-check").unwrap();
        assert_eq!(job.job_type, JobType::Agent);
        assert_eq!(job.prompt.as_deref(), Some("check health"));
        assert_eq!(job.source, "declarative");
    }

    #[test]
    fn sync_every_schedule_works() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["interval-job"]);

        let decl = zeroclaw_config::schema::CronJobDecl {
            name: None,
            job_type: "shell".to_string(),
            schedule: zeroclaw_config::schema::CronScheduleDecl::Every { every_ms: 60000 },
            command: Some("echo interval".to_string()),
            prompt: None,
            enabled: true,
            model: None,
            allowed_tools: None,
            uses_memory: true,
            session_target: None,
            delivery: None,
            shell_output_format: Default::default(),
            pre_hook: None,
        };

        let mut decls = std::collections::HashMap::new();
        decls.insert("interval-job".to_string(), decl);
        sync_declarative_jobs(&config, &decls).unwrap();

        let job = get_job(&config, "interval-job").unwrap();
        assert!(matches!(job.schedule, Schedule::Every { every_ms: 60000 }));
        assert_eq!(job.command, "echo interval");
    }

    #[test]
    fn declarative_config_parses_from_toml() {
        // Alias-keyed cron map: `[cron.<alias>]` syntax.
        let toml_str = r#"
[cron.daily-report]
name = "Daily Report"
job_type = "shell"
command = "echo report"
schedule = { kind = "cron", expr = "0 9 * * *" }

[cron.health-check]
job_type = "agent"
prompt = "Check server health"
schedule = { kind = "every", every_ms = 300000 }
        "#;

        #[derive(serde::Deserialize)]
        struct Wrap {
            cron: std::collections::HashMap<String, zeroclaw_config::schema::CronJobDecl>,
        }
        let parsed: Wrap = toml::from_str(toml_str).unwrap();
        assert_eq!(parsed.cron.len(), 2);

        let report = parsed.cron.get("daily-report").unwrap();
        assert_eq!(report.command.as_deref(), Some("echo report"));
        assert!(matches!(
            report.schedule,
            zeroclaw_config::schema::CronScheduleDecl::Cron { ref expr, .. } if expr == "0 9 * * *"
        ));

        let health = parsed.cron.get("health-check").unwrap();
        assert_eq!(health.job_type, "agent");
        assert_eq!(health.prompt.as_deref(), Some("Check server health"));
        assert!(matches!(
            health.schedule,
            zeroclaw_config::schema::CronScheduleDecl::Every { every_ms: 300_000 }
        ));
    }

    #[test]
    fn declarative_delivery_unfurl_reaches_the_stored_job() {
        let toml_str = r#"
[cron.digest]
job_type = "agent"
prompt = "Summarize the inbox"
schedule = { kind = "cron", expr = "0 * * * *" }
delivery = { mode = "announce", channel = "slack.default", to = "U123", unfurl_links = false }

[cron.plain]
job_type = "agent"
prompt = "Say hello"
schedule = { kind = "cron", expr = "0 9 * * *" }
delivery = { mode = "announce", channel = "slack.default", to = "U123" }
        "#;
        #[derive(serde::Deserialize)]
        struct Wrap {
            cron: std::collections::HashMap<String, zeroclaw_config::schema::CronJobDecl>,
        }
        let parsed: Wrap = toml::from_str(toml_str).unwrap();

        let digest_decl = parsed.cron["digest"].delivery.as_ref().unwrap();
        assert_eq!(digest_decl.unfurl_links, Some(false));
        assert_eq!(digest_decl.unfurl_media, None);
        let plain_decl = parsed.cron["plain"].delivery.as_ref().unwrap();
        assert_eq!(plain_decl.unfurl_links, None);
        assert_eq!(plain_decl.unfurl_media, None);

        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["digest", "plain"]);
        let decls = decls_map(parsed.cron.clone().into_iter().collect());
        config.cron = parsed.cron;
        sync_declarative_jobs(&config, &decls).unwrap();

        let digest = get_job(&config, "digest").unwrap();
        assert_eq!(
            digest.delivery.unfurl(),
            zeroclaw_api::channel::LinkUnfurl {
                links: Some(false),
                media: None,
            }
        );

        let plain = get_job(&config, "plain").unwrap();
        assert_eq!(
            plain.delivery.unfurl(),
            zeroclaw_api::channel::LinkUnfurl::default()
        );
        // Unset fields stay out of the stored delivery JSON, so a job that
        // never sets them stores the same JSON an older binary wrote.
        let stored = serde_json::to_string(&plain.delivery).unwrap();
        assert!(!stored.contains("unfurl"), "stored delivery: {stored}");
    }

    #[test]
    fn skip_missed_run_advances_recurring_job_next_run() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        // Keep the reference one second before a minute boundary so the test
        // exercises the exact rollover that made the old wall-clock assertion
        // flaky. The explicit UTC zone keeps the expected occurrence stable
        // across developer and CI machine timezones.
        let reference = "2026-08-25T12:34:59Z".parse::<DateTime<Utc>>().unwrap();
        let schedule = Schedule::Cron {
            expr: "* * * * *".to_string(),
            tz: Some("UTC".to_string()),
        };

        // Add a cron job that will be "overdue" — its next_run is set based
        // on the schedule from the current time, so we need to make it past.
        let job = add_job_with_schedule(&config, "test-agent", &schedule, "echo test").unwrap();

        // Force next_run into the past so the job appears overdue.
        let past = reference - ChronoDuration::hours(1);
        with_initialized_connection(&config, |conn| {
            conn.execute(
                "UPDATE cron_jobs SET next_run = ?1 WHERE id = ?2",
                params![past.to_rfc3339(), job.id],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

        // Verify it is overdue now.
        assert!(
            !all_overdue_jobs(&config, reference).unwrap().is_empty(),
            "job with past next_run must appear in overdue"
        );

        // Skip the missed run.
        let reloaded = get_job(&config, &job.id).unwrap();
        skip_missed_run(&config, &reloaded, reference).unwrap();

        // The job's next_run should be the first occurrence after the same
        // reference instant supplied to skip_missed_run.
        let updated = get_job(&config, &job.id).unwrap();
        let expected_next_run = "2026-08-25T12:35:00Z".parse::<DateTime<Utc>>().unwrap();
        assert!(
            updated.next_run > reference,
            "skip_missed_run must advance next_run to the future"
        );
        assert_eq!(updated.next_run, expected_next_run);
        assert!(updated.enabled, "recurring job must stay enabled");
    }

    #[test]
    fn skip_missed_run_disables_overdue_oneshot_job() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let run_at = Utc::now() - ChronoDuration::hours(2);
        let schedule = Schedule::At { at: run_at };
        let job = add_job_with_schedule(&config, "test-agent", &schedule, "echo once").unwrap();

        // The add_job_with_schedule should have set next_run = run_at,
        // so the job is overdue now.
        assert!(
            !all_overdue_jobs(&config, Utc::now()).unwrap().is_empty(),
            "one-shot job with past at-time must be overdue"
        );

        let reloaded = get_job(&config, &job.id).unwrap();
        skip_missed_run(&config, &reloaded, Utc::now()).unwrap();

        let updated = get_job(&config, &job.id).unwrap();
        assert!(
            !updated.enabled,
            "overdue one-shot job must be disabled after skip"
        );
        assert_eq!(
            updated.last_status.as_deref(),
            Some("skipped"),
            "one-shot job last_status must be 'skipped'"
        );
    }

    fn add_job_with_schedule(
        config: &Config,
        agent_alias: &str,
        schedule: &Schedule,
        command: &str,
    ) -> Result<CronJob> {
        let now = Utc::now();
        let job = CronJob {
            id: format!("test-job-{}", Uuid::new_v4()),
            expression: String::new(),
            schedule: schedule.clone(),
            command: command.to_string(),
            prompt: None,
            name: None,
            job_type: JobType::Shell,
            session_target: SessionTarget::Isolated,
            model: None,
            agent_alias: agent_alias.to_string(),
            enabled: true,
            delivery: DeliveryConfig::default(),
            delete_after_run: false,
            allowed_tools: None,
            uses_memory: false,
            source: "imperative".to_string(),
            shell_output_format: CronShellOutputFormat::default(),
            created_at: now,
            next_run: next_run_for_schedule(schedule, now).unwrap_or(now),
            last_run: None,
            last_status: None,
            last_output: None,
        };
        let job_type_str: String = match &job.job_type {
            JobType::Shell => "shell".to_string(),
            JobType::Agent => "agent".to_string(),
        };
        let schedule_json = serde_json::to_string(&job.schedule).unwrap();
        let delivery_json = serde_json::to_string(&job.delivery).unwrap();
        let allowed_tools_json = encode_allowed_tools(job.allowed_tools.as_ref()).unwrap();
        with_initialized_connection(config, |conn| {
            conn.execute(
                "INSERT INTO cron_jobs
                 (id, expression, command, schedule, job_type, prompt, name,
                  session_target, model, enabled, delivery, delete_after_run,
                  allowed_tools, next_run, last_run, last_status, last_output,
                  uses_memory, source, created_at, agent_alias)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)",
                params![
                    job.id,
                    job.expression,
                    job.command,
                    schedule_json,
                    job_type_str.to_string(),
                    job.prompt,
                    job.name,
                    job.session_target.as_str(),
                    job.model,
                    if job.enabled { 1 } else { 0 },
                    delivery_json,
                    if job.delete_after_run { 1 } else { 0 },
                    allowed_tools_json,
                    job.next_run.to_rfc3339(),
                    job.last_run.map(|t| t.to_rfc3339()),
                    job.last_status,
                    job.last_output,
                    if job.uses_memory { 1 } else { 0 },
                    job.source,
                    job.created_at.to_rfc3339(),
                    job.agent_alias,
                ],
            )
            .context("Failed to insert test cron job")?;
            Ok(())
        })?;
        Ok(job)
    }

    #[test]
    fn resolve_job_id_or_name_scopes_name_to_owning_agent() {
        // Same job name under two agents. Resolving by name as agent-a must
        // return only agent-a's job — no false ambiguity from agent-b's
        // identically-named job, and no reaching across the agent boundary.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let mine = add_shell_job(
            &config,
            "agent-a",
            Some("daily_sync".into()),
            Schedule::Cron {
                expr: "0 8 * * *".into(),
                tz: None,
            },
            "echo a",
            None,
        )
        .unwrap();
        add_shell_job(
            &config,
            "agent-b",
            Some("daily_sync".into()),
            Schedule::Cron {
                expr: "0 9 * * *".into(),
                tz: None,
            },
            "echo b",
            None,
        )
        .unwrap();

        let resolved = resolve_job_id_or_name(&config, "daily_sync", "agent-a").unwrap();
        assert_eq!(
            resolved, mine.id,
            "name must resolve to the caller's own job, not the other agent's"
        );
    }

    #[test]
    fn resolve_job_id_or_name_cannot_reach_another_agents_job_by_id() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let theirs = add_shell_job(
            &config,
            "agent-b",
            Some("secret_job".into()),
            Schedule::Cron {
                expr: "0 8 * * *".into(),
                tz: None,
            },
            "echo b",
            None,
        )
        .unwrap();

        let err = resolve_job_id_or_name(&config, &theirs.id, "agent-a").unwrap_err();
        assert!(
            err.to_string().contains("No cron job found"),
            "another agent's job must be unreachable by ID, got: {err}"
        );
    }

    #[test]
    fn get_job_for_agent_reports_another_agents_job_as_missing() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let theirs = add_shell_job(
            &config,
            "agent-b",
            None,
            Schedule::Cron {
                expr: "0 8 * * *".into(),
                tz: None,
            },
            "echo b",
            None,
        )
        .unwrap();

        assert!(get_job_for_agent(&config, &theirs.id, "agent-b").is_ok());
        let err = get_job_for_agent(&config, &theirs.id, "agent-a").unwrap_err();
        assert!(err.to_string().contains("not found"), "got: {err}");
    }

    #[test]
    fn resolve_job_id_or_name_cannot_reach_another_agents_job_by_name() {
        // Only agent-b owns `secret_job`; agent-a must not be able to resolve it.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        add_shell_job(
            &config,
            "agent-b",
            Some("secret_job".into()),
            Schedule::Cron {
                expr: "0 8 * * *".into(),
                tz: None,
            },
            "echo b",
            None,
        )
        .unwrap();

        let err = resolve_job_id_or_name(&config, "secret_job", "agent-a").unwrap_err();
        assert!(
            err.to_string().contains("No cron job found"),
            "another agent's job must be unresolvable by name; got: {err}"
        );
    }

    /// Regression: a declarative shell job with `shell_output_format = raw`
    /// must report `shell_output_format = raw` through `get_job()`/`list_jobs()`,
    /// resolving from the config source of truth (not the DB column).
    #[test]
    fn sync_declarative_raw_shell_job_lists_with_raw_format() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["raw-decl"]);

        let decl = zeroclaw_config::schema::CronJobDecl {
            name: Some("raw-decl".to_string()),
            job_type: "shell".to_string(),
            schedule: zeroclaw_config::schema::CronScheduleDecl::Cron {
                expr: "0 2 * * *".to_string(),
                tz: None,
            },
            command: Some("echo raw-decl-output".to_string()),
            prompt: None,
            enabled: true,
            model: None,
            allowed_tools: None,
            uses_memory: true,
            session_target: None,
            delivery: None,
            shell_output_format: zeroclaw_config::schema::CronShellOutputFormat::Raw,
            pre_hook: None,
        };
        let decls = decls_map(vec![("raw-decl".to_string(), decl.clone())]);
        // Populate config.cron so resolution finds the canonical source.
        config.cron.insert("raw-decl".to_string(), decl);
        sync_declarative_jobs(&config, &decls).unwrap();

        let job = get_job(&config, "raw-decl").unwrap();
        assert_eq!(
            job.shell_output_format,
            zeroclaw_config::schema::CronShellOutputFormat::Raw,
            "get_job must return raw format resolved from config for a declarative raw shell job"
        );
        assert_eq!(job.source, "declarative");

        let jobs = list_jobs(&config).unwrap();
        let listed = jobs
            .iter()
            .find(|j| j.id == "raw-decl")
            .expect("job in list");
        assert_eq!(
            listed.shell_output_format,
            zeroclaw_config::schema::CronShellOutputFormat::Raw,
            "list_jobs must return raw format resolved from config for a declarative raw shell job"
        );
    }

    /// Regression: an unrelated `update_job()` patch on a declarative job
    /// must not persist a config-resolved snapshot of `shell_output_format`
    /// into the DB column. After the update, a later config change must
    /// still be reflected by `get_job()`, `due_jobs()`, and
    /// `all_overdue_jobs()` — none of them may keep serving a value the
    /// unrelated update happened to freeze at update time.
    #[test]
    fn update_job_unrelated_patch_does_not_snapshot_declarative_shell_output_format() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["raw-decl"]);

        let mut decl = zeroclaw_config::schema::CronJobDecl {
            name: Some("raw-decl".to_string()),
            job_type: "shell".to_string(),
            schedule: zeroclaw_config::schema::CronScheduleDecl::Cron {
                expr: "0 2 * * *".to_string(),
                tz: None,
            },
            command: Some("echo raw-decl-output".to_string()),
            prompt: None,
            enabled: true,
            model: None,
            allowed_tools: None,
            uses_memory: true,
            session_target: None,
            delivery: None,
            shell_output_format: zeroclaw_config::schema::CronShellOutputFormat::Raw,
            pre_hook: None,
        };
        let decls = decls_map(vec![("raw-decl".to_string(), decl.clone())]);
        config.cron.insert("raw-decl".to_string(), decl.clone());
        sync_declarative_jobs(&config, &decls).unwrap();

        // Read the raw DB column value before the unrelated update.
        // sync_declarative_jobs does not write shell_output_format, so the
        // column stays at its DEFAULT ('wrapped'). Overwrite it with a
        // distinct sentinel so the test can detect if the unrelated update
        // writes the column back (which would indicate a snapshot defect).
        with_read_connection(&config, |conn| {
            conn.execute(
                "UPDATE cron_jobs SET shell_output_format = 'future-format' WHERE id = ?1",
                params!["raw-decl"],
            )
            .map_err(Into::into)
        })
        .unwrap();

        let raw_before = with_read_connection(&config, |conn| {
            let val: Option<String> = conn
                .query_row(
                    "SELECT shell_output_format FROM cron_jobs WHERE id = ?1",
                    params!["raw-decl"],
                    |row| row.get(0),
                )
                .unwrap();
            Ok(val)
        })
        .unwrap()
        .expect("row exists");
        assert_eq!(
            raw_before.as_deref(),
            Some("future-format"),
            "baseline: sentinel value must be set before unrelated update"
        );

        // Unrelated patch: only toggles `uses_memory`, never touches
        // `shell_output_format`. Must not overwrite the DB column.
        update_job(
            &config,
            "raw-decl",
            CronJobPatch {
                uses_memory: Some(false),
                ..CronJobPatch::default()
            },
        )
        .unwrap();

        // Assert the raw SQLite column was NOT modified by the unrelated update.
        let raw_after = with_read_connection(&config, |conn| {
            let val: Option<String> = conn
                .query_row(
                    "SELECT shell_output_format FROM cron_jobs WHERE id = ?1",
                    params!["raw-decl"],
                    |row| row.get(0),
                )
                .unwrap();
            Ok(val)
        })
        .unwrap()
        .expect("row exists");
        assert_eq!(
            raw_after, raw_before,
            "unrelated update must not overwrite the non-owned shell_output_format column"
        );

        // Config changes after the update — if the update had snapshotted
        // a value into the DB column, every read path below would still
        // report the old value instead of following this change.
        decl.shell_output_format = zeroclaw_config::schema::CronShellOutputFormat::Wrapped;
        config.cron.insert("raw-decl".to_string(), decl);

        let far_future = Utc::now() + ChronoDuration::days(365);

        let job = get_job(&config, "raw-decl").unwrap();
        assert_eq!(
            job.shell_output_format,
            zeroclaw_config::schema::CronShellOutputFormat::Wrapped,
            "get_job must follow the current config value, not a value snapshotted by an unrelated update"
        );
        assert!(
            !job.uses_memory,
            "the unrelated patch must still have taken effect"
        );

        let due = due_jobs(&config, far_future).unwrap();
        let due_job = due.iter().find(|j| j.id == "raw-decl").expect("job is due");
        assert_eq!(
            due_job.shell_output_format,
            zeroclaw_config::schema::CronShellOutputFormat::Wrapped,
            "due_jobs must follow the current config value, not a stored snapshot"
        );

        let overdue = all_overdue_jobs(&config, far_future).unwrap();
        let overdue_job = overdue
            .iter()
            .find(|j| j.id == "raw-decl")
            .expect("job is overdue");
        assert_eq!(
            overdue_job.shell_output_format,
            zeroclaw_config::schema::CronShellOutputFormat::Wrapped,
            "all_overdue_jobs must follow the current config value, not a stored snapshot"
        );
    }

    #[test]
    fn update_job_rejects_shell_output_format_for_declarative_job() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["decl-job"]);

        let decl = zeroclaw_config::schema::CronJobDecl {
            name: Some("decl-job".to_string()),
            job_type: "shell".to_string(),
            schedule: zeroclaw_config::schema::CronScheduleDecl::Cron {
                expr: "0 2 * * *".to_string(),
                tz: None,
            },
            command: Some("echo ok".to_string()),
            prompt: None,
            enabled: true,
            model: None,
            allowed_tools: None,
            uses_memory: true,
            session_target: None,
            delivery: None,
            shell_output_format: zeroclaw_config::schema::CronShellOutputFormat::Wrapped,
            pre_hook: None,
        };
        let decls = decls_map(vec![("decl-job".to_string(), decl.clone())]);
        config.cron.insert("decl-job".to_string(), decl);
        sync_declarative_jobs(&config, &decls).unwrap();

        let err = update_job(
            &config,
            "decl-job",
            CronJobPatch {
                shell_output_format: Some(zeroclaw_config::schema::CronShellOutputFormat::Raw),
                ..CronJobPatch::default()
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("config.toml"),
            "the core update_job boundary must reject a config-owned mutation, not silently ignore it: {err}"
        );
    }

    /// Regression: a declarative job's delivery is owned by
    /// `[cron.<id>].delivery`. Persisting a CLI patch here would look like it
    /// worked and then be silently reverted by `sync_declarative_jobs` on the
    /// next daemon start, which rewrites every declarative column from config.
    /// The second half of this test proves that revert, so the guard is
    /// justified by the behaviour rather than by assertion.
    #[test]
    fn update_job_rejects_delivery_for_declarative_job() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["decl-job"]);

        let decl = zeroclaw_config::schema::CronJobDecl {
            name: Some("decl-job".to_string()),
            job_type: "shell".to_string(),
            schedule: zeroclaw_config::schema::CronScheduleDecl::Cron {
                expr: "0 2 * * *".to_string(),
                tz: None,
            },
            command: Some("echo ok".to_string()),
            prompt: None,
            enabled: true,
            model: None,
            allowed_tools: None,
            uses_memory: true,
            session_target: None,
            delivery: None,
            shell_output_format: zeroclaw_config::schema::CronShellOutputFormat::Wrapped,
            pre_hook: None,
        };
        let decls = decls_map(vec![("decl-job".to_string(), decl.clone())]);
        config.cron.insert("decl-job".to_string(), decl);
        sync_declarative_jobs(&config, &decls).unwrap();

        let err = update_job(
            &config,
            "decl-job",
            CronJobPatch {
                delivery: Some(DeliveryConfig {
                    mode: "announce".to_string(),
                    channel: Some("telegram".to_string()),
                    to: Some("111".to_string()),
                    thread_id: None,
                    best_effort: true,
                    unfurl_links: None,
                    unfurl_media: None,
                }),
                ..CronJobPatch::default()
            },
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("config.toml"),
            "the rejection must point at the canonical source: {msg}"
        );
        assert!(
            msg.contains("[cron.decl-job].delivery"),
            "the rejection must name the exact config key to edit: {msg}"
        );

        // The stored job is untouched, and a sync would have reverted it anyway.
        let after = get_job(&config, "decl-job").unwrap();
        assert_eq!(after.delivery.mode, "none");
        sync_declarative_jobs(&config, &decls).unwrap();
        assert_eq!(
            get_job(&config, "decl-job").unwrap().delivery.mode,
            "none",
            "sync rewrites declarative delivery from config, which is why the patch is rejected"
        );
    }

    #[test]
    fn update_job_rejects_shell_output_format_for_agent_job() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["default"]);

        let job = add_agent_job(
            &config,
            "default",
            Some("agent-job".into()),
            Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "summarize logs",
            SessionTarget::Isolated,
            None,
            None,
            false,
            None,
            true,
        )
        .unwrap();

        let err = update_job(
            &config,
            &job.id,
            CronJobPatch {
                shell_output_format: Some(zeroclaw_config::schema::CronShellOutputFormat::Raw),
                ..CronJobPatch::default()
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("shell-only"),
            "the core update_job boundary must reject shell_output_format on a non-shell job: {err}"
        );
    }

    /// Regression: an orphaned declarative row (source = 'declarative' but
    /// absent from Config.cron) must be excluded from due_jobs and
    /// all_overdue_jobs. This covers the case where sync_declarative_jobs
    /// fails before stale-row cleanup (e.g. another invalid declaration
    /// aborts validation), leaving a removed row in the DB that the
    /// scheduler would otherwise still execute.
    #[test]
    fn due_jobs_excludes_orphaned_declarative_rows() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_claiming_agent(&mut config, &["orphan-decl"]);

        let decl = zeroclaw_config::schema::CronJobDecl {
            name: Some("orphan-decl".to_string()),
            job_type: "shell".to_string(),
            schedule: zeroclaw_config::schema::CronScheduleDecl::Cron {
                expr: "0 2 * * *".to_string(),
                tz: None,
            },
            command: Some("echo orphan".to_string()),
            prompt: None,
            enabled: true,
            model: None,
            allowed_tools: None,
            uses_memory: true,
            session_target: None,
            delivery: None,
            shell_output_format: zeroclaw_config::schema::CronShellOutputFormat::Wrapped,
            pre_hook: None,
        };
        let decls = decls_map(vec![("orphan-decl".to_string(), decl.clone())]);
        config.cron.insert("orphan-decl".to_string(), decl.clone());
        sync_declarative_jobs(&config, &decls).unwrap();

        // Confirm the row is in the DB with source = 'declarative'.
        let source_in_db = with_read_connection(&config, |conn| {
            let val: Option<String> = conn
                .query_row(
                    "SELECT source FROM cron_jobs WHERE id = ?1",
                    params!["orphan-decl"],
                    |row| row.get(0),
                )
                .unwrap();
            Ok(val)
        })
        .unwrap()
        .expect("row exists");
        assert_eq!(source_in_db.as_deref(), Some("declarative"));

        // Remove the declaration from config (simulating operator removal
        // while sync is broken by a separate invalid declaration).
        config.cron.remove("orphan-decl");

        let far_future = Utc::now() + ChronoDuration::days(365);

        // due_jobs must not return the orphaned row.
        let due = due_jobs(&config, far_future).unwrap();
        assert!(
            due.iter().all(|j| j.id != "orphan-decl"),
            "due_jobs must exclude orphaned declarative rows not in live config"
        );

        // all_overdue_jobs must not return it either.
        let overdue = all_overdue_jobs(&config, far_future).unwrap();
        assert!(
            overdue.iter().all(|j| j.id != "orphan-decl"),
            "all_overdue_jobs must exclude orphaned declarative rows not in live config"
        );

        // get_job still returns it (the row exists; the read path surfaces
        // it for API/admin visibility, but execution won't pick it up).
        let job = get_job(&config, "orphan-decl").unwrap();
        assert_eq!(job.source, "declarative");
    }

    #[test]
    fn opening_a_fresh_database_waits_for_a_competing_writer() {
        // A brand-new file starts in rollback-journal mode. While another
        // connection holds its write lock, the switch to WAL must wait for
        // it like every other phase, not refuse the operation at once.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let path = cron_db(&config);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let holder = Connection::open(&path).unwrap();
        holder
            .execute_batch(
                "CREATE TABLE warmup (x INTEGER); BEGIN IMMEDIATE; INSERT INTO warmup VALUES (1);",
            )
            .unwrap();
        // Started before the release thread, so a slow spawn can only make
        // the measured wait longer, never shorter than the writer's hold.
        let started = std::time::Instant::now();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            holder.execute_batch("COMMIT").unwrap();
        });

        let job = add_job(&config, "test-agent", "*/5 * * * *", "echo ok");
        let waited = started.elapsed();
        release.join().unwrap();
        let job = job.expect("a fresh database must wait out a competing writer");
        assert!(
            waited >= std::time::Duration::from_millis(250),
            "the open should have waited for the writer, returned after {waited:?}"
        );
        assert_eq!(get_job(&config, &job.id).unwrap().id, job.id);
    }

    #[test]
    fn two_connections_opening_a_fresh_database_both_succeed() {
        use std::sync::{Arc, Barrier};
        for round in 0..40 {
            let tmp = TempDir::new().unwrap();
            let config = Arc::new(test_config(&tmp));
            let barrier = Arc::new(Barrier::new(2));
            let handles: Vec<_> = (0..2)
                .map(|who| {
                    let (config, barrier) = (config.clone(), barrier.clone());
                    std::thread::spawn(move || {
                        barrier.wait();
                        add_job(&config, "test-agent", "*/5 * * * *", &format!("echo {who}"))
                            .map(|_| ())
                            .map_err(|e| format!("round {round}, opener {who}: {e:#}"))
                    })
                })
                .collect();
            for handle in handles {
                handle.join().unwrap().unwrap();
            }
        }
    }

    #[test]
    fn a_writer_outlasting_the_window_is_refused_once_at_the_window() {
        // The retry loop ends at the shared deadline: a writer held past the
        // window on a fresh file, where preparation must write, still gets
        // one retryable refusal at the window, not a longer wait or a
        // different error.
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let path = cron_db(&config);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let holder = Connection::open(&path).unwrap();
        holder
            .execute_batch(
                "CREATE TABLE warmup (x INTEGER); BEGIN IMMEDIATE; INSERT INTO warmup VALUES (1);",
            )
            .unwrap();
        let started = std::time::Instant::now();
        let result = add_job(&config, "test-agent", "*/5 * * * *", "echo again");
        let waited = started.elapsed();
        let err = result.expect_err("a writer held past the window must refuse the open");
        assert!(
            format!("{err:#}").contains(MIGRATION_CONTENTION_CONTEXT),
            "expected the retryable contention refusal, got: {err:#}"
        );
        let window = std::time::Duration::from_millis(CRON_BUSY_TIMEOUT_MS);
        assert!(
            waited >= window - std::time::Duration::from_millis(250),
            "the open gave up before the window: {waited:?}"
        );
        assert!(
            waited < window + std::time::Duration::from_millis(2500),
            "retries stretched the wait past the window: {waited:?}"
        );
        drop(holder);
    }
}
