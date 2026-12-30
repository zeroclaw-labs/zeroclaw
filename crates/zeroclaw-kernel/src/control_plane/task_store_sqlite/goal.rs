//! SQLite-backed [`GoalTaskRegistry`] implementation.

use std::collections::HashSet;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use zeroclaw_goal::task::{
    GOAL_ACCOUNTING_INCOMPLETE_REASON, GOAL_ACCOUNTING_OUTCOME_UNKNOWN_REASON, GoalDispatchStart,
};

use crate::control_plane::authority::is_authoritative;
use crate::control_plane::goal_task::{
    GoalAccountingState, GoalBlocker, GoalPauseReason, GoalPauseState, GoalPolicyTarget,
    GoalTaskRecord, GoalTaskRegistry, GoalTransitionResult, TaskContinuationContext,
};
use crate::control_plane::task_registry::{TaskKind, TaskRecord, TaskStatus};

use super::{
    SqliteTaskStore, add_column_if_missing, collect_skipping_bad_rows, insert_task_record,
    log_unreadable_task_row, row_to_record, session_disposition, status_to_db,
};

#[path = "goal_control_intents.rs"]
mod control_intents;

pub(super) fn delete_settled_start_intents(conn: &Connection, session_id: &str) -> Result<()> {
    control_intents::delete_settled_start_intents(conn, session_id)
}

fn transition_failure(conn: &Connection, task_id: &str) -> Result<GoalTransitionResult> {
    let row = conn
        .query_row(
            "SELECT 1 FROM tasks WHERE id = ?1",
            params![task_id],
            |row| row.get::<_, bool>(0),
        )
        .optional()
        .context("classify guarded goal transition failure")?;
    Ok(match row {
        None => GoalTransitionResult::Missing,
        Some(_) => GoalTransitionResult::Stale,
    })
}

fn reject_session_goal_legacy_mutation(conn: &Connection, task_id: &str) -> Result<()> {
    let session_bound = conn
        .query_row(
            "SELECT kind = 'goal' AND session_id IS NOT NULL
               AND length(trim(session_id)) > 0 FROM tasks WHERE id = ?1",
            params![task_id],
            |row| row.get::<_, bool>(0),
        )
        .optional()
        .context("classify legacy goal mutation")?
        .unwrap_or(false);
    if session_bound {
        anyhow::bail!("session-bound goals require guarded goal transition APIs");
    }
    Ok(())
}

pub(super) fn migrate_objective_schema(conn: &Connection) -> Result<()> {
    add_column_if_missing(
        conn,
        "goal_tasks",
        "objective_revision",
        "ALTER TABLE goal_tasks ADD COLUMN objective_revision INTEGER NOT NULL DEFAULT 1
             CHECK(typeof(objective_revision) = 'integer' AND objective_revision >= 1)",
    )?;
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS trg_goal_tasks_objective_immutable;
         CREATE TRIGGER IF NOT EXISTS trg_goal_tasks_objective_revision
             BEFORE UPDATE OF objective, objective_revision ON goal_tasks
             FOR EACH ROW
             WHEN (NEW.objective IS OLD.objective
                     AND NEW.objective_revision IS NOT OLD.objective_revision)
                  OR (NEW.objective IS NOT OLD.objective AND (
                       OLD.objective_revision = 9223372036854775807
                       OR NEW.objective_revision != OLD.objective_revision + 1
                       OR NOT EXISTS (
                           SELECT 1 FROM tasks WHERE id = OLD.task_id AND kind = 'goal'
                               AND session_id IS NOT NULL AND length(trim(session_id)) > 0
                               AND status IN ('running', 'paused')
                       )
                  ))
             BEGIN SELECT RAISE(ABORT, 'invalid Goal objective revision'); END;",
    )
    .context("migrate Goal objective revision")?;
    control_intents::migrate_objective_intent(conn)
}

pub(super) fn converge_schema(conn: &Connection) -> Result<()> {
    control_intents::converge_schema(conn)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS goal_tasks (
             task_id        TEXT PRIMARY KEY
                            REFERENCES tasks(id) ON DELETE CASCADE,
             objective      TEXT NOT NULL
         );",
    )
    .context("ensure Goal control table")?;
    add_column_if_missing(
        conn,
        "goal_tasks",
        "effective_token_limit",
        "ALTER TABLE goal_tasks ADD COLUMN effective_token_limit INTEGER",
    )?;
    add_column_if_missing(
        conn,
        "goal_tasks",
        "effective_cost_limit_usd",
        "ALTER TABLE goal_tasks ADD COLUMN effective_cost_limit_usd REAL",
    )?;
    add_column_if_missing(
        conn,
        "goal_tasks",
        "pause_reason",
        "ALTER TABLE goal_tasks ADD COLUMN pause_reason TEXT",
    )?;
    add_column_if_missing(
        conn,
        "goal_tasks",
        "pause_description",
        "ALTER TABLE goal_tasks ADD COLUMN pause_description TEXT",
    )?;
    add_column_if_missing(
        conn,
        "goal_tasks",
        "blockers_json",
        "ALTER TABLE goal_tasks ADD COLUMN blockers_json TEXT NOT NULL DEFAULT '[]'",
    )?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS task_continuation_contexts (
             task_id      TEXT PRIMARY KEY
                          REFERENCES tasks(id) ON DELETE CASCADE,
             context_json TEXT NOT NULL
         );
         CREATE TRIGGER IF NOT EXISTS trg_goal_tasks_require_goal_kind
             BEFORE INSERT ON goal_tasks
             FOR EACH ROW
             WHEN COALESCE((SELECT kind FROM tasks WHERE id = NEW.task_id), '') != 'goal'
             BEGIN
                 SELECT RAISE(ABORT, 'goal_tasks.task_id must reference TaskKind::Goal');
             END;",
    )
    .context("ensure Goal control tables and ownership guard")?;
    conn.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS trg_goal_tasks_effective_limits_insert
                BEFORE INSERT ON goal_tasks
                FOR EACH ROW
                WHEN (NEW.effective_token_limit IS NOT NULL AND NEW.effective_token_limit < 0)
                  OR (NEW.effective_cost_limit_usd IS NOT NULL
                      AND NOT (NEW.effective_cost_limit_usd >= 0.0
                               AND NEW.effective_cost_limit_usd <= 1.7976931348623157e308))
                BEGIN
                    SELECT RAISE(ABORT, 'goal effective limits must be non-negative finite values');
                END;
             CREATE TRIGGER IF NOT EXISTS trg_goal_tasks_effective_limits_update
                BEFORE UPDATE OF effective_token_limit, effective_cost_limit_usd ON goal_tasks
                FOR EACH ROW
                WHEN (NEW.effective_token_limit IS NOT NULL AND NEW.effective_token_limit < 0)
                  OR (NEW.effective_cost_limit_usd IS NOT NULL
                      AND NOT (NEW.effective_cost_limit_usd >= 0.0
                               AND NEW.effective_cost_limit_usd <= 1.7976931348623157e308))
                BEGIN
                    SELECT RAISE(ABORT, 'goal effective limits must be non-negative finite values');
                END;
             CREATE TRIGGER IF NOT EXISTS trg_task_continuation_contexts_require_goal_insert
                BEFORE INSERT ON task_continuation_contexts
                FOR EACH ROW
                WHEN NOT EXISTS (
                    SELECT 1
                      FROM tasks
                      JOIN goal_tasks ON goal_tasks.task_id = tasks.id
                     WHERE tasks.id = NEW.task_id
                       AND tasks.kind = 'goal'
                )
                BEGIN
                    SELECT RAISE(ABORT, 'task_continuation_contexts.task_id must reference a goal task');
                END;
             CREATE TRIGGER IF NOT EXISTS trg_task_continuation_contexts_require_goal_update
                BEFORE UPDATE OF task_id ON task_continuation_contexts
                FOR EACH ROW
                WHEN NOT EXISTS (
                    SELECT 1
                      FROM tasks
                      JOIN goal_tasks ON goal_tasks.task_id = tasks.id
                     WHERE tasks.id = NEW.task_id
                       AND tasks.kind = 'goal'
                )
                BEGIN
                    SELECT RAISE(ABORT, 'task_continuation_contexts.task_id must reference a goal task');
                END;",
        )
        .context("ensure Goal limit and continuation guards")?;
    for (column, sql) in [
        (
            "pending_call_id",
            "ALTER TABLE goal_tasks ADD COLUMN pending_call_id TEXT",
        ),
        (
            "pending_call_epoch",
            "ALTER TABLE goal_tasks ADD COLUMN pending_call_epoch INTEGER",
        ),
        (
            "accounting_state",
            "ALTER TABLE goal_tasks ADD COLUMN accounting_state TEXT NOT NULL DEFAULT 'complete'",
        ),
    ] {
        add_column_if_missing(conn, "goal_tasks", column, sql)?;
    }
    // Replace the v11 epoch guards before normalizing legacy rows. Otherwise,
    // SQLite's storage-class ordering makes an old guard treat TEXT -> INTEGER
    // repair as a rewind.
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS trg_goal_tasks_require_epoch_insert;
         DROP TRIGGER IF EXISTS trg_goal_tasks_require_epoch_update;
         DROP TRIGGER IF EXISTS trg_goal_tasks_epoch_monotonic;
         CREATE TRIGGER trg_goal_tasks_require_epoch_insert
             BEFORE INSERT ON tasks FOR EACH ROW
             WHEN NEW.kind = 'goal'
                  AND (typeof(NEW.execution_epoch) != 'integer' OR NEW.execution_epoch < 1)
             BEGIN SELECT RAISE(ABORT, 'goal tasks require integer execution_epoch >= 1'); END;
         CREATE TRIGGER trg_goal_tasks_require_epoch_update
             BEFORE UPDATE OF execution_epoch ON tasks FOR EACH ROW
             WHEN NEW.kind = 'goal'
                  AND (typeof(NEW.execution_epoch) != 'integer' OR NEW.execution_epoch < 1)
             BEGIN SELECT RAISE(ABORT, 'goal tasks require integer execution_epoch >= 1'); END;",
    )
    .context("replace Goal epoch guards before legacy normalization")?;
    // Blank legacy bindings cannot become current session identities. Clear
    // them before installing the immutable binding guard below.
    conn.execute(
        "UPDATE tasks SET session_id = NULL
             WHERE kind = 'goal' AND session_id IS NOT NULL AND length(trim(session_id)) = 0",
        [],
    )
    .context("normalize blank legacy goal session bindings")?;
    conn.execute(
        "UPDATE tasks
            SET execution_epoch = 1,
                status = CASE
                    WHEN status IN ('running', 'paused') THEN 'failed'
                    ELSE status
                END,
                error = CASE
                    WHEN status IN ('running', 'paused')
                    THEN COALESCE(error, 'goal_invalid_execution_epoch')
                    ELSE error
                END,
                finished_at = CASE
                    WHEN status IN ('running', 'paused')
                    THEN COALESCE(finished_at, ?1)
                    ELSE finished_at
                END
          WHERE kind = 'goal' AND typeof(execution_epoch) != 'integer'",
        params![chrono::Utc::now().to_rfc3339()],
    )
    .context("fail Goal rows with malformed legacy execution epochs")?;
    conn.execute(
        "UPDATE tasks SET status = 'failed',
                    error = COALESCE(error, CASE
                        WHEN session_id IS NULL THEN 'legacy_goal_missing_session'
                        ELSE 'legacy_goal_missing_objective'
                    END),
                    finished_at = COALESCE(finished_at, ?1)
             WHERE kind = 'goal' AND status IN ('running', 'paused')
               AND (session_id IS NULL OR NOT EXISTS (
                   SELECT 1 FROM goal_tasks
                    WHERE goal_tasks.task_id = tasks.id
                      AND length(trim(goal_tasks.objective)) > 0
               ))",
        params![chrono::Utc::now().to_rfc3339()],
    )
    .context("reconcile legacy goals without V1 identity or objective")?;
    conn.execute(
        "UPDATE tasks SET execution_epoch = 1
             WHERE kind = 'goal' AND session_id IS NOT NULL
               AND length(trim(session_id)) > 0 AND execution_epoch < 1",
        [],
    )
    .context("normalize legacy session-bound goal execution epochs")?;
    conn.execute_batch(
        "CREATE TRIGGER trg_goal_tasks_epoch_monotonic
             BEFORE UPDATE OF execution_epoch ON tasks FOR EACH ROW
             WHEN OLD.kind = 'goal' AND NEW.execution_epoch < OLD.execution_epoch
             BEGIN SELECT RAISE(ABORT, 'goal task execution_epoch is monotonic'); END;",
    )
    .context("install Goal epoch monotonicity guard after legacy normalization")?;
    conn.execute_batch(
            "DROP INDEX IF EXISTS idx_tasks_active_goal_context;
             CREATE UNIQUE INDEX IF NOT EXISTS idx_goal_tasks_current_session
                 ON tasks(session_id) WHERE kind = 'goal' AND session_id IS NOT NULL;
             CREATE TRIGGER IF NOT EXISTS trg_goal_tasks_require_session_insert
                 BEFORE INSERT ON tasks FOR EACH ROW
                 WHEN NEW.kind = 'goal'
                      AND (NEW.session_id IS NULL OR length(trim(NEW.session_id)) = 0)
                 BEGIN SELECT RAISE(ABORT, 'goal tasks require a nonblank session_id'); END;
             CREATE TRIGGER IF NOT EXISTS trg_goal_tasks_require_session_update
                 BEFORE UPDATE OF kind, session_id ON tasks FOR EACH ROW
                 WHEN NEW.kind = 'goal'
                      AND (NEW.session_id IS NULL OR length(trim(NEW.session_id)) = 0)
                 BEGIN SELECT RAISE(ABORT, 'goal tasks require a nonblank session_id'); END;
             CREATE TRIGGER IF NOT EXISTS trg_goal_tasks_session_immutable
                 BEFORE UPDATE OF kind, session_id ON tasks FOR EACH ROW
                 WHEN OLD.kind = 'goal'
                      AND (NEW.kind != 'goal' OR NEW.session_id IS NOT OLD.session_id)
                 BEGIN SELECT RAISE(ABORT, 'goal task session_id is immutable'); END;
             CREATE TRIGGER IF NOT EXISTS trg_goal_tasks_reject_promotion
                 BEFORE UPDATE OF kind ON tasks FOR EACH ROW
                 WHEN OLD.kind != 'goal' AND NEW.kind = 'goal'
                 BEGIN SELECT RAISE(ABORT, 'goal tasks require guarded admission'); END;
             CREATE UNIQUE INDEX IF NOT EXISTS idx_goal_tasks_pending_call
                 ON goal_tasks(pending_call_id) WHERE pending_call_id IS NOT NULL;
             CREATE TRIGGER IF NOT EXISTS trg_goal_tasks_pending_pair_insert
                 BEFORE INSERT ON goal_tasks FOR EACH ROW
                 WHEN (NEW.pending_call_id IS NULL) != (NEW.pending_call_epoch IS NULL)
                      OR (NEW.pending_call_id IS NOT NULL
                          AND (length(trim(NEW.pending_call_id)) = 0
                               OR typeof(NEW.pending_call_epoch) != 'integer'
                               OR NEW.pending_call_epoch < 1))
                 BEGIN SELECT RAISE(ABORT, 'goal pending call id and epoch must be paired and valid'); END;
             CREATE TRIGGER IF NOT EXISTS trg_goal_tasks_pending_pair_update
                 BEFORE UPDATE OF pending_call_id, pending_call_epoch ON goal_tasks FOR EACH ROW
                 WHEN (NEW.pending_call_id IS NULL) != (NEW.pending_call_epoch IS NULL)
                      OR (NEW.pending_call_id IS NOT NULL
                          AND (length(trim(NEW.pending_call_id)) = 0
                               OR typeof(NEW.pending_call_epoch) != 'integer'
                               OR NEW.pending_call_epoch < 1))
                 BEGIN SELECT RAISE(ABORT, 'goal pending call id and epoch must be paired and valid'); END;
             CREATE TRIGGER IF NOT EXISTS trg_goal_tasks_state_values_insert
                 BEFORE INSERT ON goal_tasks FOR EACH ROW
                 WHEN NEW.accounting_state NOT IN ('complete', 'missing', 'invalid', 'outcome_unknown')
                 BEGIN SELECT RAISE(ABORT, 'goal accounting state is invalid'); END;
             CREATE TRIGGER IF NOT EXISTS trg_goal_tasks_state_values_update
                 BEFORE UPDATE OF accounting_state ON goal_tasks FOR EACH ROW
                 WHEN NEW.accounting_state NOT IN ('complete', 'missing', 'invalid', 'outcome_unknown')
                 BEGIN SELECT RAISE(ABORT, 'goal accounting state is invalid'); END;",
    )
    .context("ensure session-bound Goal control guards")?;
    for (column, sql) in [
        (
            "pending_tool_batch_id",
            "ALTER TABLE goal_tasks ADD COLUMN pending_tool_batch_id TEXT",
        ),
        (
            "pending_tool_epoch",
            "ALTER TABLE goal_tasks ADD COLUMN pending_tool_epoch INTEGER",
        ),
    ] {
        add_column_if_missing(conn, "goal_tasks", column, sql)?;
    }
    conn.execute_batch(
        "DROP INDEX IF EXISTS idx_goal_tasks_pending_tool_batch;
             CREATE TRIGGER IF NOT EXISTS trg_goal_tasks_pending_tool_pair_insert
                 BEFORE INSERT ON goal_tasks FOR EACH ROW
                 WHEN (NEW.pending_tool_batch_id IS NULL) != (NEW.pending_tool_epoch IS NULL)
                      OR (NEW.pending_tool_batch_id IS NOT NULL
                          AND (length(trim(NEW.pending_tool_batch_id)) = 0
                               OR typeof(NEW.pending_tool_epoch) != 'integer'
                               OR NEW.pending_tool_epoch < 1))
                 BEGIN SELECT RAISE(ABORT, 'goal pending tool batch id and epoch must be paired and valid'); END;
             CREATE TRIGGER IF NOT EXISTS trg_goal_tasks_pending_tool_pair_update
                 BEFORE UPDATE OF pending_tool_batch_id, pending_tool_epoch ON goal_tasks FOR EACH ROW
                 WHEN (NEW.pending_tool_batch_id IS NULL) != (NEW.pending_tool_epoch IS NULL)
                      OR (NEW.pending_tool_batch_id IS NOT NULL
                          AND (length(trim(NEW.pending_tool_batch_id)) = 0
                               OR typeof(NEW.pending_tool_epoch) != 'integer'
                               OR NEW.pending_tool_epoch < 1))
                 BEGIN SELECT RAISE(ABORT, 'goal pending tool batch id and epoch must be paired and valid'); END;
        ",
    )
    .context("ensure Goal tool-pairing guards")?;
    // New and provisional v8 databases both need the immutable-objective
    // guard. Existing provisional `success_criteria` columns remain ignored.
    conn.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS trg_goal_tasks_objective_immutable
             BEFORE UPDATE OF objective ON goal_tasks
             FOR EACH ROW
             WHEN NEW.objective IS NOT OLD.objective
             BEGIN SELECT RAISE(ABORT, 'goal objective is immutable'); END;",
    )
    .context("ensure immutable Goal objective guard")?;
    Ok(())
}

fn read_goal_extension(conn: &Connection, task_id: &str) -> Result<Option<GoalTaskRecord>> {
    conn.query_row(
            "SELECT task_id, objective, objective_revision, effective_token_limit, effective_cost_limit_usd,
                    pause_reason, pause_description, blockers_json,
                    pending_call_id, pending_call_epoch, pending_tool_batch_id,
                    pending_tool_epoch, accounting_state
             FROM goal_tasks WHERE task_id = ?1",
            params![task_id],
            row_to_goal_task,
        )
        .optional()
        .context("get goal task")
}

impl SqliteTaskStore {
    fn resume_checked(
        &self,
        task_id: &str,
        session_id: &str,
        expected_epoch: i64,
        owner_pid: u32,
        owner_boot_id: &str,
        selection: Option<(&str, &str)>,
    ) -> Result<GoalTransitionResult> {
        let mut conn = self.conn.lock();
        let tx = if selection.is_some() {
            // Lock before reading the pending question, not after validating the answer.
            conn.transaction_with_behavior(TransactionBehavior::Immediate)
        } else {
            conn.transaction()
        }
        .context("start guarded goal resume")?;
        if let Some((id, answer)) = selection {
            let goal = read_goal_extension(&tx, task_id)?;
            let Some(input) = goal.and_then(|goal| goal.pending_input()) else {
                return transition_failure(&tx, task_id);
            };
            if input.request_id != id || !input.choices.iter().any(|choice| choice == answer) {
                return Ok(GoalTransitionResult::Stale);
            }
        }
        let updated = tx.execute(
            "UPDATE tasks
                SET status = 'running', execution_epoch = execution_epoch + 1,
                    owner_pid = ?4, owner_boot_id = ?5, heartbeat_at = NULL
              WHERE id = ?1 AND kind = 'goal' AND session_id = ?2
                AND status = 'paused' AND execution_epoch = ?3
                AND execution_epoch < 9223372036854775807
                AND EXISTS (
                    SELECT 1 FROM goal_tasks
                     WHERE task_id = tasks.id AND accounting_state = 'complete'
                       AND pending_call_id IS NULL AND pending_call_epoch IS NULL
                       AND pending_tool_batch_id IS NULL AND pending_tool_epoch IS NULL
                )
                AND NOT EXISTS (
                    SELECT 1 FROM goal_session_dispositions WHERE session_id = ?2
                )",
            params![
                task_id,
                session_id,
                expected_epoch,
                owner_pid as i64,
                owner_boot_id
            ],
        )?;
        if updated == 0 {
            return transition_failure(&tx, task_id);
        }
        tx.execute(
            "UPDATE goal_tasks
                SET pause_reason = NULL, pause_description = NULL, blockers_json = '[]'
              WHERE task_id = ?1",
            params![task_id],
        )?;
        tx.commit().context("commit guarded goal resume")?;
        Ok(GoalTransitionResult::Applied)
    }

    /// Fence a Goal interrupted by a previous daemon without reconstructing its
    /// process-local transcript. A pending operation is fail-closed; a settled
    /// operation becomes resumable after restart.
    pub fn reconcile_goal_boot_state(&self, boot_id: &str) -> Result<u64> {
        let mut conn = self.conn.lock();
        let recoverable_goals = {
            let mut statement = conn
                .prepare(
                    "SELECT * FROM tasks
                      WHERE kind = 'goal' AND session_id IS NOT NULL
                        AND owner_boot_id != ?1
                        AND (
                            status IN ('running', 'paused')
                            OR (
                                status IN ('completed', 'failed', 'cancelled', 'lost', 'timed_out')
                                AND EXISTS (
                                    SELECT 1 FROM goal_tasks
                                     WHERE task_id = tasks.id
                                       AND (pending_call_id IS NOT NULL
                                            OR pending_call_epoch IS NOT NULL
                                            OR pending_tool_batch_id IS NOT NULL
                                            OR pending_tool_epoch IS NOT NULL)
                                )
                            )
                        )",
                )
                .context("prepare interrupted goal ownership query")?;
            let mut rows = statement
                .query(params![boot_id])
                .context("query interrupted goal ownership")?;
            collect_skipping_bad_rows(&mut rows).context("decode interrupted goal ownership")?
        };
        conn.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS goal_recovery_candidates (
                 task_id TEXT PRIMARY KEY,
                 owner_pid INTEGER NOT NULL,
                 owner_boot_id TEXT NOT NULL
             );
             DELETE FROM goal_recovery_candidates;",
        )
        .context("reset in-memory goal recovery candidates")?;
        {
            let mut insert = conn
                .prepare(
                    "INSERT INTO goal_recovery_candidates (task_id, owner_pid, owner_boot_id)
                     VALUES (?1, ?2, ?3)",
                )
                .context("prepare goal recovery candidate insert")?;
            for goal in recoverable_goals
                .iter()
                .filter(|goal| is_authoritative(goal))
            {
                insert
                    .execute(params![
                        &goal.id,
                        goal.owner_pid as i64,
                        &goal.owner_boot_id
                    ])
                    .context("record authoritative goal recovery candidate")?;
            }
        }
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("start goal boot reconciliation")?;
        // An outstanding session operation owns recovery for its exact target.
        // Check after acquiring the writer, since another process can prepare
        // an operation after the ownership scan above.
        tx.execute(
            "DELETE FROM goal_recovery_candidates
              WHERE EXISTS (
                    SELECT 1 FROM tasks t JOIN goal_session_dispositions d
                      ON d.session_id = t.session_id AND d.task_id = t.id
                     AND d.execution_epoch = t.execution_epoch
                     WHERE t.id = goal_recovery_candidates.task_id
              )",
            [],
        )
        .context("retain disposition-owned Goals for session recovery")?;
        let now = chrono::Utc::now().to_rfc3339();
        control_intents::abandon_previous_boot(&tx, boot_id, &now)?;
        let daemon_restart = pause_reason_to_db(GoalPauseReason::DaemonRestart)?;

        let missing_extension = tx
            .execute(
                "UPDATE tasks
                    SET status = 'failed', error = 'goal_control_state_missing',
                        finished_at = COALESCE(finished_at, ?2),
                        execution_epoch = CASE
                            WHEN execution_epoch < 9223372036854775807
                            THEN execution_epoch + 1
                            ELSE execution_epoch
                        END
                  WHERE kind = 'goal' AND session_id IS NOT NULL
                    AND owner_boot_id != ?1
                    AND EXISTS (SELECT 1 FROM goal_recovery_candidates
                                WHERE task_id = tasks.id AND owner_pid = tasks.owner_pid
                                  AND owner_boot_id = tasks.owner_boot_id)
                    AND status IN ('running', 'paused')
                    AND NOT EXISTS (
                        SELECT 1 FROM goal_tasks WHERE task_id = tasks.id
                    )",
                params![boot_id, &now],
            )
            .context("fail interrupted Goal without control extension")?;

        tx.execute(
            "UPDATE goal_tasks SET accounting_state = 'outcome_unknown'
              WHERE task_id IN (
                    SELECT id FROM tasks
                     WHERE kind = 'goal' AND session_id IS NOT NULL
                       AND owner_boot_id != ?1
                       AND EXISTS (SELECT 1 FROM goal_recovery_candidates
                                   WHERE task_id = tasks.id AND owner_pid = tasks.owner_pid
                                     AND owner_boot_id = tasks.owner_boot_id)
              ) AND (pending_call_id IS NOT NULL OR pending_call_epoch IS NOT NULL)",
            params![boot_id],
        )
        .context("classify interrupted goal accounting")?;

        let cleared_terminal_pending = tx
            .execute(
                "UPDATE goal_tasks
                    SET pending_call_id = NULL, pending_call_epoch = NULL
                  WHERE task_id IN (
                        SELECT id FROM tasks
                         WHERE kind = 'goal' AND session_id IS NOT NULL
                           AND status IN ('completed', 'failed', 'cancelled', 'lost', 'timed_out')
                           AND owner_boot_id != ?1
                           AND EXISTS (SELECT 1 FROM goal_recovery_candidates
                                       WHERE task_id = tasks.id AND owner_pid = tasks.owner_pid
                                         AND owner_boot_id = tasks.owner_boot_id)
                  ) AND accounting_state = 'outcome_unknown'
                    AND (pending_call_id IS NOT NULL OR pending_call_epoch IS NOT NULL)",
                params![boot_id],
            )
            .context("clear classified interrupted terminal goal operation")?;

        tx.execute(
            "UPDATE goal_tasks
                SET pending_call_id = NULL, pending_call_epoch = NULL
              WHERE task_id IN (
                    SELECT id FROM tasks
                     WHERE kind = 'goal' AND session_id IS NOT NULL
                       AND owner_boot_id != ?1
                       AND EXISTS (SELECT 1 FROM goal_recovery_candidates
                                   WHERE task_id = tasks.id AND owner_pid = tasks.owner_pid
                                     AND owner_boot_id = tasks.owner_boot_id)
                       AND status IN ('running', 'paused')
              ) AND accounting_state = 'outcome_unknown'
                AND (pending_call_id IS NOT NULL OR pending_call_epoch IS NOT NULL)",
            params![boot_id],
        )
        .context("clear classified interrupted goal operation")?;

        let failed_accounting = tx
            .execute(
                "UPDATE tasks
                    SET status = 'failed', error = CASE (
                            SELECT accounting_state FROM goal_tasks
                             WHERE task_id = tasks.id
                        )
                        WHEN 'missing' THEN 'accounting_missing_or_invalid'
                        WHEN 'invalid' THEN 'accounting_missing_or_invalid'
                        ELSE 'accounting_outcome_unknown'
                    END,
                        finished_at = COALESCE(finished_at, ?2),
                        execution_epoch = CASE
                            WHEN status IN ('running', 'paused')
                                 AND execution_epoch < 9223372036854775807
                            THEN execution_epoch + 1
                            ELSE execution_epoch
                        END
                  WHERE kind = 'goal' AND session_id IS NOT NULL
                    AND owner_boot_id != ?1
                    AND EXISTS (SELECT 1 FROM goal_recovery_candidates
                                WHERE task_id = tasks.id AND owner_pid = tasks.owner_pid
                                  AND owner_boot_id = tasks.owner_boot_id)
                    AND status IN ('running', 'paused')
                    AND EXISTS (
                        SELECT 1 FROM goal_tasks
                         WHERE task_id = tasks.id
                           AND (pending_call_id IS NOT NULL OR pending_call_epoch IS NOT NULL
                                OR accounting_state != 'complete')
                    )",
                params![boot_id, &now],
            )
            .context("fail interrupted goal accounting")?;

        let failed_tool_pairing = tx
            .execute(
                "UPDATE tasks
                    SET status = 'failed', error = 'goal_tool_pairing_incomplete',
                        finished_at = COALESCE(finished_at, ?2),
                        execution_epoch = CASE
                            WHEN status IN ('running', 'paused')
                                 AND execution_epoch < 9223372036854775807
                            THEN execution_epoch + 1
                            ELSE execution_epoch
                        END
                  WHERE kind = 'goal' AND session_id IS NOT NULL
                    AND owner_boot_id != ?1
                    AND EXISTS (SELECT 1 FROM goal_recovery_candidates
                                WHERE task_id = tasks.id AND owner_pid = tasks.owner_pid
                                  AND owner_boot_id = tasks.owner_boot_id)
                    AND status IN ('running', 'paused')
                    AND EXISTS (
                        SELECT 1 FROM goal_tasks
                         WHERE task_id = tasks.id
                           AND (pending_tool_batch_id IS NOT NULL
                                OR pending_tool_epoch IS NOT NULL)
                    )",
                params![boot_id, &now],
            )
            .context("fail interrupted Goal with unpaired tool batch")?;

        tx.execute(
            "UPDATE goal_tasks
                SET pending_tool_batch_id = NULL, pending_tool_epoch = NULL
              WHERE task_id IN (
                    SELECT id FROM tasks
                     WHERE kind = 'goal' AND session_id IS NOT NULL
                       AND owner_boot_id != ?1
                       AND EXISTS (SELECT 1 FROM goal_recovery_candidates
                                   WHERE task_id = tasks.id AND owner_pid = tasks.owner_pid
                                     AND owner_boot_id = tasks.owner_boot_id)
              ) AND (pending_tool_batch_id IS NOT NULL OR pending_tool_epoch IS NOT NULL)",
            params![boot_id],
        )
        .context("clear classified interrupted Goal tool batch")?;

        tx.execute(
            "UPDATE goal_tasks
                SET pause_reason = ?2, pause_description = 'daemon restart', blockers_json = '[]'
              WHERE task_id IN (
                    SELECT id FROM tasks
                     WHERE kind = 'goal' AND session_id IS NOT NULL
                       AND status = 'running' AND owner_boot_id != ?1
                       AND EXISTS (SELECT 1 FROM goal_recovery_candidates
                                   WHERE task_id = tasks.id AND owner_pid = tasks.owner_pid
                                     AND owner_boot_id = tasks.owner_boot_id)
                       AND execution_epoch < 9223372036854775807
                ) AND pending_call_id IS NULL AND pending_call_epoch IS NULL
                    AND pending_tool_batch_id IS NULL AND pending_tool_epoch IS NULL
                    AND accounting_state = 'complete'",
            params![boot_id, daemon_restart],
        )
        .context("mark interrupted goal pause")?;

        let paused = tx
            .execute(
                "UPDATE tasks
                    SET status = 'paused', execution_epoch = execution_epoch + 1
                  WHERE kind = 'goal' AND session_id IS NOT NULL AND status = 'running'
                    AND owner_boot_id != ?1 AND execution_epoch < 9223372036854775807
                    AND EXISTS (SELECT 1 FROM goal_recovery_candidates
                                WHERE task_id = tasks.id AND owner_pid = tasks.owner_pid
                                  AND owner_boot_id = tasks.owner_boot_id)
                    AND EXISTS (
                        SELECT 1 FROM goal_tasks
                         WHERE task_id = tasks.id
                           AND pending_call_id IS NULL AND pending_call_epoch IS NULL
                           AND pending_tool_batch_id IS NULL AND pending_tool_epoch IS NULL
                           AND accounting_state = 'complete'
                    )",
                params![boot_id],
            )
            .context("pause interrupted goal")?;

        let exhausted = tx
            .execute(
                "UPDATE tasks
                    SET status = 'failed', error = 'goal_epoch_exhausted',
                        finished_at = COALESCE(finished_at, ?2)
                  WHERE kind = 'goal' AND session_id IS NOT NULL AND status = 'running'
                    AND owner_boot_id != ?1 AND execution_epoch = 9223372036854775807
                    AND EXISTS (SELECT 1 FROM goal_recovery_candidates
                                WHERE task_id = tasks.id AND owner_pid = tasks.owner_pid
                                  AND owner_boot_id = tasks.owner_boot_id)
                    AND EXISTS (
                        SELECT 1 FROM goal_tasks
                         WHERE task_id = tasks.id
                           AND pending_call_id IS NULL AND pending_call_epoch IS NULL
                           AND pending_tool_batch_id IS NULL AND pending_tool_epoch IS NULL
                           AND accounting_state = 'complete'
                    )",
                params![boot_id, &now],
            )
            .context("fail exhausted goal epoch")?;
        tx.commit().context("commit goal boot reconciliation")?;
        Ok((missing_extension
            + failed_accounting
            + failed_tool_pairing
            + cleared_terminal_pending
            + paused
            + exhausted) as u64)
    }

    /// Pause the exact running Goal after its live executor and admitted
    /// operations have drained. Interruption is not a user choice, a verifier
    /// blocker or a daemon restart, so it carries no invented pause reason.
    #[doc(hidden)]
    pub async fn pause_running_goal_for_session_interruption(
        &self,
        task_id: &str,
        session_id: &str,
        expected_epoch: i64,
    ) -> Result<GoalTransitionResult> {
        session_disposition::validate_zero_code_session(session_id)?;
        let _dispatch_gate = self.goal_dispatch_gates.gate(session_id).lock_owned().await;
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction()
            .context("begin guarded interrupted Goal pause")?;
        let changed = tx
            .execute(
                "UPDATE tasks
                SET status = 'paused', error = NULL, finished_at = NULL,
                    execution_epoch = execution_epoch + 1
              WHERE id = ?1 AND kind = 'goal' AND session_id = ?2
                AND status = 'running' AND execution_epoch = ?3
                AND execution_epoch < 9223372036854775807
                AND EXISTS (
                    SELECT 1 FROM goal_tasks WHERE task_id = tasks.id
                      AND pending_call_id IS NULL AND pending_call_epoch IS NULL
                      AND pending_tool_batch_id IS NULL AND pending_tool_epoch IS NULL
                      AND accounting_state = 'complete'
                )
                AND NOT EXISTS (
                    SELECT 1 FROM goal_session_dispositions WHERE session_id = ?2
                )",
                params![task_id, session_id, expected_epoch],
            )
            .context("fence interrupted Goal epoch")?;
        if changed == 0 {
            return transition_failure(&tx, task_id);
        }
        tx.execute(
            "UPDATE goal_tasks
                SET pause_reason = NULL, pause_description = NULL, blockers_json = '[]'
              WHERE task_id = ?1",
            params![task_id],
        )
        .context("clear obsolete pause metadata for interrupted Goal")?;
        tx.commit()
            .context("commit guarded interrupted Goal pause")?;
        Ok(GoalTransitionResult::Applied)
    }
}

fn ensure_goal_task_identity(task: &TaskRecord, goal: &GoalTaskRecord) -> Result<()> {
    if task.kind != TaskKind::Goal {
        anyhow::bail!("goal task {} must use TaskKind::Goal", task.id);
    }
    if task.id != goal.task_id {
        anyhow::bail!(
            "goal task id mismatch: TaskRecord id {} does not match GoalTaskRecord task_id {}",
            task.id,
            goal.task_id
        );
    }
    Ok(())
}

fn pause_reason_to_db(reason: GoalPauseReason) -> Result<String> {
    let value = serde_json::to_value(reason).context("serialize goal pause reason")?;
    value
        .as_str()
        .map(str::to_owned)
        .context("serialized goal pause reason is not a string")
}

fn pause_reason_from_db(value: Option<String>) -> Result<Option<GoalPauseReason>> {
    value
        .map(|value| {
            serde_json::from_value(serde_json::Value::String(value.clone()))
                .with_context(|| format!("unknown goal pause reason {value:?}"))
        })
        .transpose()
}

fn blockers_to_db(blockers: &[GoalBlocker]) -> Result<String> {
    serde_json::to_string(blockers).context("serialize goal blockers")
}

fn blockers_from_db(value: String) -> rusqlite::Result<Vec<GoalBlocker>> {
    serde_json::from_str(&value).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, e.into())
    })
}

fn continuation_context_to_db(context: &TaskContinuationContext) -> Result<String> {
    serde_json::to_string(context).context("serialize task continuation context")
}

fn continuation_context_from_db(value: String) -> rusqlite::Result<TaskContinuationContext> {
    serde_json::from_str(&value).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, e.into())
    })
}

fn token_limit_to_db(value: u64) -> Result<i64> {
    i64::try_from(value)
        .with_context(|| format!("effective token limit {value} exceeds SQLite INTEGER domain"))
}

fn token_limit_from_db(value: Option<i64>) -> rusqlite::Result<Option<u64>> {
    value
        .map(|value| {
            u64::try_from(value).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Integer,
                    e.into(),
                )
            })
        })
        .transpose()
}

fn cost_limit_to_db(value: f64) -> Result<f64> {
    if !value.is_finite() || value < 0.0 {
        anyhow::bail!("effective cost limit must be a non-negative finite value");
    }
    Ok(value)
}

fn cost_limit_from_db(value: Option<f64>) -> rusqlite::Result<Option<f64>> {
    match value {
        Some(value) if !value.is_finite() || value < 0.0 => {
            Err(rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Real,
                format!("invalid effective cost limit {value}").into(),
            ))
        }
        other => Ok(other),
    }
}

fn goal_limits_to_db(
    token_limit: Option<u64>,
    cost_limit_usd: Option<f64>,
) -> Result<(Option<i64>, Option<f64>)> {
    Ok((
        token_limit.map(token_limit_to_db).transpose()?,
        cost_limit_usd.map(cost_limit_to_db).transpose()?,
    ))
}

fn row_to_goal_task(row: &rusqlite::Row<'_>) -> rusqlite::Result<GoalTaskRecord> {
    let pause_reason = pause_reason_from_db(row.get("pause_reason")?).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, e.into())
    })?;
    Ok(GoalTaskRecord {
        task_id: row.get("task_id")?,
        objective: row.get("objective")?,
        objective_revision: row.get("objective_revision")?,
        effective_token_limit: token_limit_from_db(row.get("effective_token_limit")?)?,
        effective_cost_limit_usd: cost_limit_from_db(row.get("effective_cost_limit_usd")?)?,
        pause_reason,
        pause_description: row.get("pause_description")?,
        blockers: blockers_from_db(row.get("blockers_json")?)?,
        pending_call_id: row.get("pending_call_id")?,
        pending_call_epoch: row.get("pending_call_epoch")?,
        pending_tool_batch_id: row.get("pending_tool_batch_id")?,
        pending_tool_epoch: row.get("pending_tool_epoch")?,
        accounting_state: match row.get::<_, String>("accounting_state")?.as_str() {
            "complete" => GoalAccountingState::Complete,
            "missing" => GoalAccountingState::Missing,
            "invalid" => GoalAccountingState::Invalid,
            "outcome_unknown" => GoalAccountingState::OutcomeUnknown,
            value => {
                return Err(rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    format!("invalid goal accounting state {value}").into(),
                ));
            }
        },
    })
}

fn accounting_state_to_db(state: GoalAccountingState) -> &'static str {
    match state {
        GoalAccountingState::Complete => "complete",
        GoalAccountingState::Missing => "missing",
        GoalAccountingState::Invalid => "invalid",
        GoalAccountingState::OutcomeUnknown => "outcome_unknown",
    }
}

fn insert_goal_task_record(conn: &Connection, rec: GoalTaskRecord) -> Result<()> {
    let pause_reason = rec.pause_reason.map(pause_reason_to_db).transpose()?;
    let blockers_json = blockers_to_db(&rec.blockers)?;
    let (effective_token_limit, effective_cost_limit_usd) =
        goal_limits_to_db(rec.effective_token_limit, rec.effective_cost_limit_usd)?;
    conn.execute(
        "INSERT INTO goal_tasks
            (task_id, objective, effective_token_limit, effective_cost_limit_usd,
             pause_reason, pause_description, blockers_json,
             pending_call_id, pending_call_epoch, pending_tool_batch_id,
             pending_tool_epoch, accounting_state, objective_revision)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
        ",
        params![
            rec.task_id,
            rec.objective,
            effective_token_limit,
            effective_cost_limit_usd,
            pause_reason,
            rec.pause_description,
            blockers_json,
            rec.pending_call_id,
            rec.pending_call_epoch,
            rec.pending_tool_batch_id,
            rec.pending_tool_epoch,
            accounting_state_to_db(rec.accounting_state),
            rec.objective_revision,
        ],
    )
    .context("insert goal task record")?;
    Ok(())
}

fn update_goal_pause_record(
    conn: &Connection,
    task_id: &str,
    pause: Option<GoalPauseState>,
) -> Result<usize> {
    let (reason, description, blockers_json) = match pause {
        Some(pause) => (
            Some(pause_reason_to_db(pause.reason)?),
            pause.description,
            blockers_to_db(&pause.blockers)?,
        ),
        None => (None, None, blockers_to_db(&[])?),
    };
    conn.execute(
        "UPDATE goal_tasks
            SET pause_reason = ?1,
                pause_description = ?2,
                blockers_json = ?3
          WHERE task_id = ?4",
        params![reason, description, blockers_json, task_id],
    )
    .context("update goal pause state")
}

fn ensure_goal_task_row(conn: &Connection, task_id: &str) -> Result<()> {
    let exists = conn
        .query_row(
            "SELECT EXISTS(
                 SELECT 1
                   FROM tasks
                   JOIN goal_tasks ON goal_tasks.task_id = tasks.id
                  WHERE tasks.id = ?1
                    AND tasks.kind = 'goal'
             )",
            params![task_id],
            |row| row.get::<_, i64>(0),
        )
        .context("verify goal task row")?
        != 0;
    if !exists {
        anyhow::bail!("goal task {task_id} has no canonical TaskKind::Goal row and goal extension");
    }
    Ok(())
}

fn upsert_continuation_context(
    conn: &Connection,
    task_id: &str,
    context: &TaskContinuationContext,
) -> Result<()> {
    conn.execute(
        "INSERT INTO task_continuation_contexts (task_id, context_json)
         VALUES (?1, ?2)
         ON CONFLICT(task_id) DO UPDATE
             SET context_json = excluded.context_json",
        params![task_id, continuation_context_to_db(context)?],
    )
    .context("upsert task continuation context")?;
    Ok(())
}

#[async_trait::async_trait]
impl GoalTaskRegistry for SqliteTaskStore {
    async fn record_control_intent(
        &self,
        intent: &zeroclaw_goal::task::GoalControlIntent,
    ) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("begin guarded Goal control intent recording")?;
        if session_disposition::is_outstanding(&tx, &intent.session_id)? {
            anyhow::bail!("session disposition fences new Goal controls");
        }
        control_intents::record(&tx, intent)?;
        tx.commit()
            .context("commit guarded Goal control intent recording")
    }

    async fn claim_control_intent(
        &self,
        intent_id: &str,
        owner_boot_id: &str,
    ) -> Result<GoalTransitionResult> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("begin guarded Goal control intent claim")?;
        let blocked = tx
            .query_row(
                "SELECT EXISTS(
                SELECT 1 FROM goal_control_intents i JOIN goal_session_dispositions d
                  ON i.session_id = d.session_id WHERE i.intent_id = ?1
             )",
                params![intent_id],
                |row| row.get::<_, bool>(0),
            )
            .context("check disposition fence for Goal control claim")?;
        if blocked {
            return Ok(GoalTransitionResult::Stale);
        }
        let result = control_intents::claim(&tx, intent_id, owner_boot_id)?;
        tx.commit()
            .context("commit guarded Goal control intent claim")?;
        Ok(result)
    }

    async fn settle_control_intent(
        &self,
        intent_id: &str,
        settlement: zeroclaw_goal::task::GoalControlIntentSettlement,
    ) -> Result<GoalTransitionResult> {
        control_intents::settle(&self.conn.lock(), intent_id, settlement)
    }

    async fn latest_active_goal_for_agent(&self, agent: &str) -> Result<Option<TaskRecord>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare_cached(
                "SELECT * FROM tasks
              WHERE agent = ?1
                AND kind = 'goal'
                AND status IN ('running','paused')
              ORDER BY started_at DESC, rowid DESC
              LIMIT 1",
            )
            .context("prepare latest active goal by agent")?;
        let mut rows = stmt
            .query(params![agent])
            .context("query latest active goal by agent")?;
        while let Some(row) = rows.next().context("iterate latest active goal by agent")? {
            match row_to_record(row) {
                Ok(task) => return Ok(Some(task)),
                Err(error) => log_unreadable_task_row(error),
            }
        }
        Ok(None)
    }

    async fn latest_active_goal_for_context(
        &self,
        agent: &str,
        originator_route: Option<&str>,
        principal_id: Option<&str>,
    ) -> Result<Option<TaskRecord>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare_cached(
                "SELECT * FROM tasks
              WHERE agent = ?1
                AND kind = 'goal'
                AND status IN ('running','paused')
                AND (?2 IS NULL OR originator_route = ?2)
                AND (?3 IS NULL OR principal_id = ?3)
              ORDER BY started_at DESC, rowid DESC
              LIMIT 1",
            )
            .context("prepare latest active goal by context")?;
        let mut rows = stmt
            .query(params![agent, originator_route, principal_id])
            .context("query latest active goal by context")?;
        while let Some(row) = rows
            .next()
            .context("iterate latest active goal by context")?
        {
            match row_to_record(row) {
                Ok(task) => return Ok(Some(task)),
                Err(error) => log_unreadable_task_row(error),
            }
        }
        Ok(None)
    }

    async fn latest_active_goal_id_for_context(
        &self,
        agent: &str,
        originator_route: Option<&str>,
        principal_id: Option<&str>,
    ) -> Result<Option<String>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare_cached(
                "SELECT id FROM tasks
                 WHERE agent = ?1
                   AND kind = 'goal'
                   AND status IN ('running','paused')
                   AND (?2 IS NULL OR originator_route = ?2)
                   AND (?3 IS NULL OR principal_id = ?3)
                 ORDER BY started_at DESC, rowid DESC
                 LIMIT 1",
            )
            .context("prepare latest active goal id by context")?;
        stmt.query_row(params![agent, originator_route, principal_id], |row| {
            row.get::<_, String>(0)
        })
        .optional()
        .context("query latest active goal id by context")
    }

    async fn get_goal_task(&self, task_id: &str) -> Result<Option<GoalTaskRecord>> {
        read_goal_extension(&self.conn.lock(), task_id)
    }

    async fn update_goal_limits(
        &self,
        task_id: &str,
        token_limit: Option<u64>,
        cost_limit_usd: Option<f64>,
    ) -> Result<()> {
        let (effective_token_limit, effective_cost_limit_usd) =
            goal_limits_to_db(token_limit, cost_limit_usd)?;
        let conn = self.conn.lock();
        reject_session_goal_legacy_mutation(&conn, task_id)?;
        let updated = conn
            .execute(
                "UPDATE goal_tasks
                SET effective_token_limit = ?1,
                    effective_cost_limit_usd = ?2
              WHERE task_id = ?3",
                params![effective_token_limit, effective_cost_limit_usd, task_id],
            )
            .context("update goal effective limits")?;
        if updated == 0 {
            anyhow::bail!("goal task {task_id} has no goal extension row");
        }
        Ok(())
    }

    async fn update_goal_pause(&self, task_id: &str, pause: Option<GoalPauseState>) -> Result<()> {
        let conn = self.conn.lock();
        reject_session_goal_legacy_mutation(&conn, task_id)?;
        let updated = update_goal_pause_record(&conn, task_id, pause)?;
        if updated == 0 {
            anyhow::bail!("goal task {task_id} has no goal extension row");
        }
        Ok(())
    }

    async fn set_continuation_context(
        &self,
        task_id: &str,
        context: Option<TaskContinuationContext>,
    ) -> Result<()> {
        // V1 Goal Mode deliberately keeps this compatibility record readable
        // but never writes it; only legacy sessionless Goal rows can use this
        // pre-existing mutation path.
        let conn = self.conn.lock();
        reject_session_goal_legacy_mutation(&conn, task_id)?;
        ensure_goal_task_row(&conn, task_id)?;
        match context {
            Some(context) => upsert_continuation_context(&conn, task_id, &context)?,
            None => {
                conn.execute(
                    "DELETE FROM task_continuation_contexts WHERE task_id = ?1",
                    params![task_id],
                )
                .context("delete task continuation context")?;
            }
        }
        Ok(())
    }

    async fn get_continuation_context(
        &self,
        task_id: &str,
    ) -> Result<Option<TaskContinuationContext>> {
        let conn = self.conn.lock();
        ensure_goal_task_row(&conn, task_id)?;
        conn.query_row(
            "SELECT context_json
             FROM task_continuation_contexts WHERE task_id = ?1",
            params![task_id],
            |row| continuation_context_from_db(row.get("context_json")?),
        )
        .optional()
        .context("get task continuation context")
    }

    async fn current_goal_for_session(&self, session_id: &str) -> Result<Option<TaskRecord>> {
        if session_id.trim().is_empty() {
            return Ok(None);
        }
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT * FROM tasks WHERE kind = 'goal' AND session_id = ?1",
            params![session_id],
            row_to_record,
        )
        .optional()
        .context("get current goal for session")
    }

    async fn list_nonterminal_session_goals(&self) -> Result<Vec<TaskRecord>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare_cached(
                "SELECT * FROM tasks
                  WHERE kind = 'goal' AND status IN ('running', 'paused')
                  ORDER BY rowid ASC",
            )
            .context("prepare nonterminal session goal policy query")?;
        let rows = stmt
            .query_map([], row_to_record)
            .context("query nonterminal session goals for policy")?;
        rows.map(|row| row.context("decode nonterminal session Goal during policy classification"))
            .collect()
    }

    async fn cancel_policy_targets(
        &self,
        targets: &[GoalPolicyTarget],
    ) -> Result<GoalTransitionResult> {
        if targets.is_empty() {
            return Ok(GoalTransitionResult::Applied);
        }

        let mut unique = HashSet::with_capacity(targets.len());
        for target in targets {
            target.validate()?;
            anyhow::ensure!(
                unique.insert(target.task_id.as_str()),
                "policy cancellation target task id is duplicated"
            );
        }

        // Use the same boundary as pause/finish. Take each session gate once,
        // in a shared order for overlapping batches, before taking SQLite.
        let mut sessions: Vec<_> = targets
            .iter()
            .map(|target| target.session_id.as_str())
            .collect();
        sessions.sort_unstable();
        sessions.dedup();
        let mut dispatch_gates = Vec::with_capacity(sessions.len());
        for session_id in sessions {
            dispatch_gates.push(self.goal_dispatch_gates.gate(session_id).lock_owned().await);
        }

        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("start atomic goal policy revocation")?;
        let finished_at = chrono::Utc::now().to_rfc3339();
        for target in targets {
            let updated = tx
                .execute(
                    "UPDATE tasks
                    SET status = 'cancelled', error = 'policy_revoked',
                        finished_at = COALESCE(finished_at, ?4),
                        execution_epoch = CASE WHEN execution_epoch < 9223372036854775807
                            THEN execution_epoch + 1 ELSE execution_epoch END
                  WHERE id = ?1 AND kind = 'goal' AND session_id = ?2
                    AND status IN ('running', 'paused') AND execution_epoch = ?3",
                    params![
                        &target.task_id,
                        &target.session_id,
                        target.execution_epoch,
                        &finished_at,
                    ],
                )
                .context("apply exact goal policy revocation")?;
            if updated == 0 {
                return transition_failure(&tx, &target.task_id);
            }
        }
        tx.commit()
            .context("commit atomic goal policy revocation")?;
        Ok(GoalTransitionResult::Applied)
    }

    async fn terminal_reason_for_session_goal(
        &self,
        task_id: &str,
        session_id: &str,
    ) -> Result<Option<String>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT error FROM tasks
              WHERE id = ?1 AND kind = 'goal' AND session_id = ?2
                AND status IN ('completed', 'failed', 'cancelled', 'lost', 'timed_out')",
            params![task_id, session_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map(Option::flatten)
        .context("get terminal session Goal reason")
    }

    async fn create_or_replace_session_goal(
        &self,
        mut task: TaskRecord,
        goal: GoalTaskRecord,
    ) -> Result<GoalTransitionResult> {
        ensure_goal_task_identity(&task, &goal)?;
        let session_id = task
            .session_id
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .context("new goal requires a nonblank session_id")?;
        if !matches!(
            (task.status, goal.pause_reason),
            (TaskStatus::Running, None)
                | (TaskStatus::Paused, Some(GoalPauseReason::OperatorPaused))
        ) || task.finished_at.is_some()
            || goal.pause_description.is_some()
            || !goal.blockers.is_empty()
            || goal.objective_revision != 1
        {
            anyhow::bail!(
                "new session goals require a clean initial running or operator-paused state"
            );
        }
        if goal.objective.trim().is_empty() {
            anyhow::bail!("new session goals require an objective");
        }
        if goal.pending_call_id.is_some()
            || goal.pending_call_epoch.is_some()
            || goal.pending_tool_batch_id.is_some()
            || goal.pending_tool_epoch.is_some()
            || goal.accounting_state != GoalAccountingState::Complete
        {
            anyhow::bail!("new session goals must not include pending or incomplete state");
        }
        task.execution_epoch = 1;
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("start create or replace session goal transaction")?;
        if session_disposition::is_outstanding(&tx, session_id)? {
            return Ok(GoalTransitionResult::Stale);
        }
        let requested_id_exists = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1)",
                params![&task.id],
                |row| row.get::<_, bool>(0),
            )
            .context("check proposed session goal task identity")?;
        if requested_id_exists {
            anyhow::bail!("new session goal task id already exists");
        }
        let current = tx
            .query_row(
                "SELECT * FROM tasks WHERE kind = 'goal' AND session_id = ?1",
                params![session_id],
                row_to_record,
            )
            .optional()
            .context("read current session goal")?;
        if let Some(current) = current {
            if !current.status.is_terminal() {
                return Ok(GoalTransitionResult::Stale);
            }
            // The session key can be shared by distinct Matrix identities
            // after compatibility normalization. A terminal predecessor is
            // still an audit record for its exact durable principal, so only
            // that principal may replace it.
            if current.principal_id != task.principal_id {
                return Ok(GoalTransitionResult::Stale);
            }
            let settled = tx
                .query_row(
                    "SELECT pending_call_id IS NULL AND pending_call_epoch IS NULL
                           AND pending_tool_batch_id IS NULL AND pending_tool_epoch IS NULL
                       FROM goal_tasks WHERE task_id = ?1",
                    params![&current.id],
                    |row| row.get::<_, bool>(0),
                )
                .optional()
                .context("check terminal goal settlement")?
                // A missing extension is corrupt terminal control state, but
                // it cannot carry an unsettled operation. Allow replacement
                // to remove the stranded row and recover the session slot.
                .unwrap_or(true);
            if !settled {
                return Ok(GoalTransitionResult::Stale);
            }
            tx.execute("DELETE FROM tasks WHERE id = ?1", params![&current.id])
                .context("delete terminal session goal control state")?;
        }
        insert_task_record(&tx, task)?;
        insert_goal_task_record(&tx, goal)?;
        tx.commit()
            .context("commit create or replace session goal transaction")?;
        Ok(GoalTransitionResult::Applied)
    }

    async fn begin_operation_dispatch(
        &self,
        task_id: &str,
        session_id: &str,
        expected_epoch: i64,
        pending_call_id: &str,
    ) -> Result<Option<GoalDispatchStart>> {
        let gate = self.goal_dispatch_gates.gate(session_id).lock_owned().await;
        let conn = self.conn.lock();
        let found = conn
            .query_row(
                "SELECT 1 FROM tasks t JOIN goal_tasks g ON g.task_id = t.id
                  WHERE t.id = ?1 AND t.kind = 'goal' AND t.session_id = ?2
                    AND t.status = 'running' AND t.execution_epoch = ?3
                    AND g.pending_call_id = ?4 AND g.pending_call_epoch = ?3
                    AND NOT EXISTS (
                        SELECT 1 FROM goal_session_dispositions WHERE session_id = ?2
                    )",
                params![task_id, session_id, expected_epoch, pending_call_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .context("check Goal operation dispatch fence")?
            .is_some();
        Ok(found.then(|| GoalDispatchStart::new(gate)))
    }

    async fn pause_session_goal(
        &self,
        task_id: &str,
        session_id: &str,
        expected_epoch: i64,
        pause: GoalPauseState,
    ) -> Result<GoalTransitionResult> {
        let require_clean_stop = pause.blockers.iter().any(|b| b.input_revision.is_some())
            || matches!(
                pause.reason,
                GoalPauseReason::ContextWindow
                    | GoalPauseReason::PendingToolApproval
                    | GoalPauseReason::IdenticalToolOutput
                    | GoalPauseReason::TurnTimeout
            );
        let reason = pause_reason_to_db(pause.reason)?;
        let blockers = blockers_to_db(&pause.blockers)?;
        let dispatch_gate = self.goal_dispatch_gates.gate(session_id).lock_owned().await;
        let mut conn = self.conn.lock();
        let tx = conn.transaction().context("start guarded goal pause")?;
        let updated = tx.execute(
            "UPDATE tasks
                SET status = 'paused', error = NULL, finished_at = NULL,
                    execution_epoch = execution_epoch + 1
              WHERE id = ?1 AND kind = 'goal' AND session_id = ?2
                AND status = 'running' AND execution_epoch = ?3
                AND execution_epoch < 9223372036854775807
                AND EXISTS (
                    SELECT 1 FROM goal_tasks WHERE task_id = tasks.id
                    AND (?4 = 0 OR (
                        accounting_state = 'complete'
                        AND pending_call_id IS NULL AND pending_call_epoch IS NULL
                        AND pending_tool_batch_id IS NULL AND pending_tool_epoch IS NULL
                    ))
                )
                AND NOT EXISTS (
                    SELECT 1 FROM goal_session_dispositions WHERE session_id = ?2
                )",
            params![task_id, session_id, expected_epoch, require_clean_stop],
        )?;
        if updated == 0 {
            return transition_failure(&tx, task_id);
        }
        tx.execute(
            "UPDATE goal_tasks
                SET pause_reason = ?1, pause_description = ?2, blockers_json = ?3
              WHERE task_id = ?4",
            params![reason, pause.description, blockers, task_id],
        )?;
        tx.commit().context("commit guarded goal pause")?;
        drop(conn);
        drop(dispatch_gate);
        Ok(GoalTransitionResult::Applied)
    }

    async fn resume_session_goal(
        &self,
        task_id: &str,
        session_id: &str,
        expected_epoch: i64,
        owner_pid: u32,
        owner_boot_id: &str,
    ) -> Result<GoalTransitionResult> {
        self.resume_checked(
            task_id,
            session_id,
            expected_epoch,
            owner_pid,
            owner_boot_id,
            None,
        )
    }

    async fn resume_session_goal_with_input(
        &self,
        task_id: &str,
        session_id: &str,
        expected_epoch: i64,
        owner_pid: u32,
        owner_boot_id: &str,
        selection: (&str, &str),
    ) -> Result<GoalTransitionResult> {
        self.resume_checked(
            task_id,
            session_id,
            expected_epoch,
            owner_pid,
            owner_boot_id,
            Some(selection),
        )
    }

    async fn finish_session_goal(
        &self,
        task_id: &str,
        session_id: &str,
        expected_epoch: i64,
        status: TaskStatus,
        error: Option<String>,
    ) -> Result<GoalTransitionResult> {
        if !status.is_terminal() {
            anyhow::bail!("guarded goal finish requires a terminal task status");
        }
        let dispatch_gate = self.goal_dispatch_gates.gate(session_id).lock_owned().await;
        let mut conn = self.conn.lock();
        let tx = conn.transaction().context("start guarded goal finish")?;
        let mut updated = tx.execute(
            "UPDATE tasks
                SET status = ?4, error = ?5, finished_at = COALESCE(finished_at, ?6),
                    execution_epoch = CASE WHEN execution_epoch < 9223372036854775807
                        THEN execution_epoch + 1 ELSE execution_epoch END
              WHERE id = ?1 AND kind = 'goal' AND session_id = ?2
                AND status IN ('running', 'paused') AND execution_epoch = ?3
                AND NOT EXISTS (
                    SELECT 1 FROM goal_session_dispositions WHERE session_id = ?2
                )",
            params![
                task_id,
                session_id,
                expected_epoch,
                status_to_db(status),
                error,
                chrono::Utc::now().to_rfc3339(),
            ],
        )?;
        if updated == 0
            && status == TaskStatus::Failed
            && matches!(
                error.as_deref(),
                Some(GOAL_ACCOUNTING_INCOMPLETE_REASON | GOAL_ACCOUNTING_OUTCOME_UNKNOWN_REASON)
            )
        {
            // A pause may fence an already-admitted operation before its
            // accounting settles. Fail only that immediately succeeding
            // paused epoch, and only while its accounting is still unsafe.
            // A cancellation, replacement, or complete settlement must win.
            updated = tx.execute(
                "UPDATE tasks
                    SET status = 'failed', error = ?4,
                        finished_at = COALESCE(finished_at, ?5),
                        execution_epoch = CASE WHEN execution_epoch < 9223372036854775807
                            THEN execution_epoch + 1 ELSE execution_epoch END
                  WHERE id = ?1 AND kind = 'goal' AND session_id = ?2
                    AND status = 'paused' AND ?3 < 9223372036854775807
                    AND execution_epoch = ?3 + 1
                    AND EXISTS (
                        SELECT 1 FROM goal_tasks WHERE task_id = tasks.id
                          AND (accounting_state != 'complete'
                               OR pending_call_id IS NOT NULL
                               OR pending_call_epoch IS NOT NULL)
                    )",
                params![
                    task_id,
                    session_id,
                    expected_epoch,
                    error,
                    chrono::Utc::now().to_rfc3339()
                ],
            )?;
        }
        if updated == 0 {
            return transition_failure(&tx, task_id);
        }
        tx.commit().context("commit guarded goal finish")?;
        drop(conn);
        drop(dispatch_gate);
        Ok(GoalTransitionResult::Applied)
    }

    async fn admit_pending_operation(
        &self,
        task_id: &str,
        session_id: &str,
        expected_epoch: i64,
        pending_call_id: &str,
    ) -> Result<GoalTransitionResult> {
        if pending_call_id.trim().is_empty() {
            anyhow::bail!("goal pending call id must be nonblank");
        }
        let conn = self.conn.lock();
        let updated = conn.execute(
            "UPDATE goal_tasks
                SET pending_call_id = ?4, pending_call_epoch = ?3
              WHERE task_id = ?1 AND pending_call_id IS NULL AND pending_call_epoch IS NULL
                AND accounting_state = 'complete'
                AND EXISTS (
                    SELECT 1 FROM tasks
                     WHERE id = goal_tasks.task_id AND kind = 'goal' AND session_id = ?2
                       AND status = 'running' AND execution_epoch = ?3
                )
                AND NOT EXISTS (
                    SELECT 1 FROM goal_session_dispositions WHERE session_id = ?2
                )",
            params![task_id, session_id, expected_epoch, pending_call_id],
        )?;
        if updated == 0 {
            return transition_failure(&conn, task_id);
        }
        Ok(GoalTransitionResult::Applied)
    }

    async fn settle_pending_operation(
        &self,
        task_id: &str,
        session_id: &str,
        admitted_epoch: i64,
        pending_call_id: &str,
        accounting_state: GoalAccountingState,
    ) -> Result<GoalTransitionResult> {
        let conn = self.conn.lock();
        let updated = conn.execute(
            "UPDATE goal_tasks
                SET pending_call_id = NULL, pending_call_epoch = NULL, accounting_state = ?5
              WHERE task_id = ?1 AND pending_call_id = ?4 AND pending_call_epoch = ?3
                AND EXISTS (
                    SELECT 1 FROM tasks
                     WHERE id = goal_tasks.task_id AND kind = 'goal' AND session_id = ?2
                )",
            params![
                task_id,
                session_id,
                admitted_epoch,
                pending_call_id,
                accounting_state_to_db(accounting_state),
            ],
        )?;
        if updated == 0 {
            return transition_failure(&conn, task_id);
        }
        Ok(GoalTransitionResult::Applied)
    }

    async fn admit_pending_tool_batch(
        &self,
        task_id: &str,
        session_id: &str,
        expected_epoch: i64,
        batch_id: &str,
    ) -> Result<GoalTransitionResult> {
        if batch_id.trim().is_empty() {
            anyhow::bail!("goal pending tool batch id must be nonblank");
        }
        let conn = self.conn.lock();
        let updated = conn.execute(
            "UPDATE goal_tasks
                SET pending_tool_batch_id = ?4, pending_tool_epoch = ?3
              WHERE task_id = ?1
                AND ((pending_tool_batch_id IS NULL AND pending_tool_epoch IS NULL)
                     OR (pending_tool_batch_id = ?4 AND pending_tool_epoch = ?3))
                AND accounting_state = 'complete'
                AND EXISTS (
                    SELECT 1 FROM tasks
                     WHERE id = goal_tasks.task_id AND kind = 'goal' AND session_id = ?2
                       AND status = 'running' AND execution_epoch = ?3
                )",
            params![task_id, session_id, expected_epoch, batch_id],
        )?;
        if updated == 0 {
            return transition_failure(&conn, task_id);
        }
        Ok(GoalTransitionResult::Applied)
    }

    async fn settle_pending_tool_batch(
        &self,
        task_id: &str,
        session_id: &str,
        admitted_epoch: i64,
        batch_id: &str,
    ) -> Result<GoalTransitionResult> {
        let conn = self.conn.lock();
        let updated = conn.execute(
            "UPDATE goal_tasks
                SET pending_tool_batch_id = NULL, pending_tool_epoch = NULL
              WHERE task_id = ?1
                AND pending_tool_batch_id = ?4 AND pending_tool_epoch = ?3
                AND EXISTS (
                    SELECT 1 FROM tasks
                     WHERE id = goal_tasks.task_id AND kind = 'goal' AND session_id = ?2
                )",
            params![task_id, session_id, admitted_epoch, batch_id],
        )?;
        if updated == 0 {
            return transition_failure(&conn, task_id);
        }
        Ok(GoalTransitionResult::Applied)
    }

    async fn fail_unpaired_tool_batch(
        &self,
        task_id: &str,
        session_id: &str,
        expected_epoch: i64,
        admitted_epoch: i64,
        batch_id: &str,
    ) -> Result<GoalTransitionResult> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("start atomic Goal tool-pairing failure")?;
        let cleared = tx.execute(
            "UPDATE goal_tasks
                SET pending_tool_batch_id = NULL, pending_tool_epoch = NULL
              WHERE task_id = ?1
                AND pending_tool_batch_id = ?5 AND pending_tool_epoch = ?4
                AND EXISTS (
                    SELECT 1 FROM tasks
                     WHERE id = goal_tasks.task_id AND kind = 'goal' AND session_id = ?2
                       AND ((status = 'running' AND execution_epoch = ?3)
                            OR status = 'paused')
                )",
            params![
                task_id,
                session_id,
                expected_epoch,
                admitted_epoch,
                batch_id
            ],
        )?;
        if cleared == 0 {
            return transition_failure(&tx, task_id);
        }
        let failed = tx.execute(
            "UPDATE tasks
                SET status = 'failed', error = 'goal_tool_pairing_incomplete',
                    finished_at = COALESCE(finished_at, ?4),
                    execution_epoch = CASE WHEN execution_epoch < 9223372036854775807
                        THEN execution_epoch + 1 ELSE execution_epoch END
              WHERE id = ?1 AND kind = 'goal' AND session_id = ?2
                AND ((status = 'running' AND execution_epoch = ?3)
                     OR status = 'paused')",
            params![
                task_id,
                session_id,
                expected_epoch,
                chrono::Utc::now().to_rfc3339(),
            ],
        )?;
        if failed == 0 {
            return transition_failure(&tx, task_id);
        }
        tx.commit()
            .context("commit atomic Goal tool-pairing failure")?;
        Ok(GoalTransitionResult::Applied)
    }

    async fn clear_terminal_tool_batch(
        &self,
        task_id: &str,
        session_id: &str,
        admitted_epoch: i64,
        batch_id: &str,
    ) -> Result<GoalTransitionResult> {
        let conn = self.conn.lock();
        let updated = conn.execute(
            "UPDATE goal_tasks
                SET pending_tool_batch_id = NULL, pending_tool_epoch = NULL
              WHERE task_id = ?1
                AND pending_tool_batch_id = ?4 AND pending_tool_epoch = ?3
                AND EXISTS (
                    SELECT 1 FROM tasks
                     WHERE id = goal_tasks.task_id AND kind = 'goal' AND session_id = ?2
                       AND status IN ('completed', 'failed', 'cancelled', 'lost', 'timed_out')
                )",
            params![task_id, session_id, admitted_epoch, batch_id],
        )?;
        if updated == 0 {
            return transition_failure(&conn, task_id);
        }
        Ok(GoalTransitionResult::Applied)
    }

    async fn update_session_goal_limits(
        &self,
        task_id: &str,
        session_id: &str,
        expected_epoch: i64,
        token_limit: Option<u64>,
        cost_limit_usd: Option<f64>,
    ) -> Result<GoalTransitionResult> {
        let (tokens, cost) = goal_limits_to_db(token_limit, cost_limit_usd)?;
        let _dispatch_gate = self.goal_dispatch_gates.gate(session_id).lock_owned().await;
        let conn = self.conn.lock();
        let updated = conn.execute(
            "UPDATE goal_tasks
                SET effective_token_limit = ?4, effective_cost_limit_usd = ?5
              WHERE task_id = ?1
                AND EXISTS (
                    SELECT 1 FROM tasks
                     WHERE id = goal_tasks.task_id AND kind = 'goal' AND session_id = ?2
                       AND status IN ('running', 'paused') AND execution_epoch = ?3
                )
                AND NOT EXISTS (
                    SELECT 1 FROM goal_session_dispositions WHERE session_id = ?2
                )",
            params![task_id, session_id, expected_epoch, tokens, cost],
        )?;
        if updated == 0 {
            return transition_failure(&conn, task_id);
        }
        Ok(GoalTransitionResult::Applied)
    }

    async fn update_session_goal_objective(
        &self,
        task_id: &str,
        session_id: &str,
        principal_id: Option<&str>,
        expected_epoch: i64,
        expected_revision: i64,
        objective: &str,
    ) -> Result<GoalTransitionResult> {
        zeroclaw_commands::goal::validate_goal_objective(objective)
            .map_err(|error| anyhow::Error::msg(format!("{error:?}")))?;
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("begin guarded Goal objective update")?;
        let current: Option<String> = tx
            .query_row(
                "SELECT goal_tasks.objective FROM goal_tasks
                 JOIN tasks ON tasks.id = goal_tasks.task_id
                 WHERE tasks.id = ?1 AND tasks.kind = 'goal' AND tasks.session_id = ?2
                   AND tasks.principal_id IS ?3 AND tasks.execution_epoch = ?4
                   AND tasks.status IN ('running', 'paused')
                   AND goal_tasks.objective_revision = ?5
                   AND NOT EXISTS (
                       SELECT 1 FROM goal_session_dispositions WHERE session_id = ?2
                   )",
                params![
                    task_id,
                    session_id,
                    principal_id,
                    expected_epoch,
                    expected_revision
                ],
                |row| row.get(0),
            )
            .optional()
            .context("check guarded Goal objective update")?;
        let Some(current) = current else {
            return transition_failure(&tx, task_id);
        };
        if current != objective {
            let next_revision = expected_revision
                .checked_add(1)
                .context("Goal objective revision exhausted")?;
            tx.execute(
                "UPDATE goal_tasks SET objective = ?2, objective_revision = ?3
                 WHERE task_id = ?1",
                params![task_id, objective, next_revision],
            )
            .context("update the Goal objective and revision")?;
        }
        tx.commit()
            .context("commit guarded Goal objective update")?;
        Ok(GoalTransitionResult::Applied)
    }

    async fn delete_session_goal(
        &self,
        task_id: &str,
        session_id: &str,
        expected_epoch: i64,
    ) -> Result<GoalTransitionResult> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction().context("start guarded goal deletion")?;
        let deleted = tx.execute(
            "DELETE FROM tasks
              WHERE id = ?1 AND kind = 'goal' AND session_id = ?2
                AND status IN ('completed', 'failed', 'cancelled', 'lost', 'timed_out')
                AND execution_epoch = ?3
                AND NOT EXISTS (
                    SELECT 1 FROM goal_tasks
                     WHERE task_id = tasks.id
                       AND (pending_call_id IS NOT NULL OR pending_call_epoch IS NOT NULL
                            OR pending_tool_batch_id IS NOT NULL OR pending_tool_epoch IS NOT NULL)
                )
                AND NOT EXISTS (
                    SELECT 1 FROM goal_session_dispositions WHERE session_id = ?2
                )",
            params![task_id, session_id, expected_epoch],
        )?;
        if deleted == 0 {
            return transition_failure(&tx, task_id);
        }
        delete_settled_start_intents(&tx, session_id)?;
        tx.commit().context("commit guarded goal deletion")?;
        Ok(GoalTransitionResult::Applied)
    }
}

#[cfg(test)]
pub(super) fn restore_v15_objective_schema(store: &SqliteTaskStore) {
    let db = store.conn.lock();
    let table_sql: String = db
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name = 'goal_control_intents'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let old_sql = table_sql.replace(",'set_objective'", "");
    assert_ne!(old_sql, table_sql);
    db.execute_batch(&format!(
        "DROP TRIGGER trg_goal_tasks_objective_revision;
         ALTER TABLE goal_tasks DROP COLUMN objective_revision;
         CREATE TRIGGER trg_goal_tasks_objective_immutable BEFORE UPDATE OF objective
             ON goal_tasks WHEN NEW.objective IS NOT OLD.objective
             BEGIN SELECT RAISE(ABORT, 'Goal objective is immutable'); END;
         ALTER TABLE goal_control_intents RENAME TO fixture_intents;
         {old_sql};
         INSERT INTO goal_control_intents SELECT * FROM fixture_intents;
         DROP TABLE fixture_intents;
         CREATE INDEX idx_goal_control_intents_session_state ON goal_control_intents(session_id, state);
         CREATE INDEX idx_goal_control_intents_boot ON goal_control_intents(owner_boot_id);
         PRAGMA user_version = 15;"
    ))
    .unwrap();
}

#[cfg(test)]
#[path = "goal_control_intent_tests.rs"]
mod control_intent_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_plane::goal_task::{GoalBlockerKind, GoalTaskRegistry};
    use crate::control_plane::task_registry::{TaskKind, TaskRegistry, TaskStatus};
    use rusqlite::params;
    use zeroclaw_goal::control::dispose_unowned_session_goal;

    fn rec(id: &str, agent: &str, owner_pid: u32, boot: &str) -> TaskRecord {
        TaskRecord {
            id: id.into(),
            kind: TaskKind::Delegate,
            agent: agent.into(),
            status: TaskStatus::Running,
            owner_pid,
            owner_boot_id: boot.into(),
            heartbeat_at: None,
            depth: 0,
            parent_id: None,
            originator_route: None,
            originator_chain: Vec::new(),
            delivered: false,
            idem_key: None,
            principal_id: None,
            session_id: None,
            execution_epoch: 0,
            started_at: "2026-06-18T00:00:00Z".into(),
            finished_at: None,
        }
    }

    fn goal_record(task_id: &str, objective: &str) -> GoalTaskRecord {
        GoalTaskRecord {
            task_id: task_id.into(),
            objective: objective.into(),
            effective_token_limit: None,
            effective_cost_limit_usd: None,
            pause_reason: None,
            pause_description: None,
            blockers: Vec::new(),
            ..GoalTaskRecord::default()
        }
    }

    #[tokio::test]
    async fn paused_creation_and_objective_edits_preserve_identity_and_budget_after_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let mut task = rec("goal-edit", "main", 1, "boot-1");
        task.kind = TaskKind::Goal;
        task.status = TaskStatus::Paused;
        task.session_id = Some("goal-session".into());
        task.principal_id = Some("test-principal".into());
        task.execution_epoch = 1;
        let mut goal = goal_record(&task.id, "first");
        goal.pause_reason = Some(GoalPauseReason::OperatorPaused);
        goal.effective_token_limit = Some(50);
        {
            let store = SqliteTaskStore::new(directory.path()).unwrap();
            assert_eq!(
                store
                    .create_or_replace_session_goal(task.clone(), goal.clone())
                    .await
                    .unwrap(),
                GoalTransitionResult::Applied
            );
            for (principal, revision, objective, expected) in [
                (
                    Some("wrong-principal"),
                    1,
                    "reject",
                    GoalTransitionResult::Stale,
                ),
                (
                    Some("test-principal"),
                    1,
                    "second",
                    GoalTransitionResult::Applied,
                ),
                (
                    Some("test-principal"),
                    2,
                    "second",
                    GoalTransitionResult::Applied,
                ),
                (
                    Some("test-principal"),
                    1,
                    "reject",
                    GoalTransitionResult::Stale,
                ),
                (
                    Some("test-principal"),
                    2,
                    "first",
                    GoalTransitionResult::Applied,
                ),
            ] {
                assert_eq!(
                    store
                        .update_session_goal_objective(
                            &task.id,
                            "goal-session",
                            principal,
                            1,
                            revision,
                            objective,
                        )
                        .await
                        .unwrap(),
                    expected
                );
            }
        }
        let store = SqliteTaskStore::new(directory.path()).unwrap();
        assert_eq!(
            store
                .current_goal_for_session("goal-session")
                .await
                .unwrap()
                .unwrap()
                .status,
            TaskStatus::Paused
        );
        let restored = store.get_goal_task(&task.id).await.unwrap().unwrap();
        assert_eq!(
            restored,
            GoalTaskRecord {
                objective_revision: 3,
                ..goal
            }
        );
        assert_eq!(
            store
                .resume_session_goal(&task.id, "goal-session", 1, 1, "boot-1")
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        let resumed = store
            .current_goal_for_session("goal-session")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (resumed.id, resumed.status, resumed.execution_epoch),
            (task.id, TaskStatus::Running, 2)
        );
    }

    /// Build a pre-v8 fixture without weakening the production session guard.
    /// These rows exercise readable legacy data only; new Goal admission uses
    /// `create_or_replace_session_goal`.
    fn insert_legacy_goal(store: &SqliteTaskStore, mut task: TaskRecord, goal: GoalTaskRecord) {
        task.session_id = None;
        task.execution_epoch = 0;
        let conn = store.conn.lock();
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS trg_goal_tasks_require_session_insert;
             DROP TRIGGER IF EXISTS trg_goal_tasks_require_session_update;
             DROP TRIGGER IF EXISTS trg_goal_tasks_require_epoch_insert;",
        )
        .unwrap();
        insert_task_record(&conn, task).unwrap();
        insert_goal_task_record(&conn, goal).unwrap();
    }

    /// Pre-v8 fixture for a corrupt or incomplete canonical Goal row.
    fn insert_legacy_goal_without_extension(store: &SqliteTaskStore, mut task: TaskRecord) {
        task.session_id = None;
        task.execution_epoch = 0;
        let conn = store.conn.lock();
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS trg_goal_tasks_require_session_insert;
             DROP TRIGGER IF EXISTS trg_goal_tasks_require_session_update;
             DROP TRIGGER IF EXISTS trg_goal_tasks_require_epoch_insert;",
        )
        .unwrap();
        insert_task_record(&conn, task).unwrap();
    }

    fn continuation_context() -> TaskContinuationContext {
        TaskContinuationContext {
            channel: "telegram".into(),
            channel_alias: Some("main".into()),
            reply_target: "chat-1".into(),
            sender: "alice".into(),
            thread_ts: None,
            interruption_scope_id: Some("scope-1".into()),
            conversation_scope:
                crate::control_plane::goal_task::TaskContinuationConversationScope::Sender,
        }
    }

    #[tokio::test]
    async fn boot_recovery_clears_a_terminal_tool_marker() {
        let store = SqliteTaskStore::new_in_memory().unwrap();
        let mut task = rec("terminal-tool-marker", "main", 999_999, "old-boot");
        task.kind = TaskKind::Goal;
        task.session_id = Some("matrix-terminal-tool-marker".to_owned());
        task.execution_epoch = 1;
        let session_id = task.session_id.clone().unwrap();
        assert_eq!(
            store
                .create_or_replace_session_goal(task, goal_record("terminal-tool-marker", "finish"))
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        assert_eq!(
            store
                .admit_pending_tool_batch("terminal-tool-marker", &session_id, 1, "tool-marker")
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        assert_eq!(
            store
                .finish_session_goal(
                    "terminal-tool-marker",
                    &session_id,
                    1,
                    TaskStatus::Cancelled,
                    Some("operator_cancelled".to_owned()),
                )
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );

        store.reconcile_goal_boot_state("new-boot").unwrap();
        let goal = store
            .get_goal_task("terminal-tool-marker")
            .await
            .unwrap()
            .unwrap();
        assert!(goal.pending_tool_batch_id.is_none());
        assert!(goal.pending_tool_epoch.is_none());
    }

    #[tokio::test]
    async fn latest_active_goal_for_agent_resolves_in_sql() {
        let s = SqliteTaskStore::new_in_memory().unwrap();

        let mut old_goal = rec("old-goal", "main", 1, "boot-1");
        old_goal.kind = TaskKind::Goal;
        old_goal.originator_route = Some("route-old".into());
        old_goal.started_at = "2026-06-18T00:00:00Z".into();
        insert_legacy_goal_without_extension(&s, old_goal);

        let mut newer_terminal_goal = rec("done-goal", "main", 1, "boot-1");
        newer_terminal_goal.kind = TaskKind::Goal;
        newer_terminal_goal.started_at = "2026-06-20T00:00:00Z".into();
        insert_legacy_goal_without_extension(&s, newer_terminal_goal);
        s.update_status("done-goal", TaskStatus::Completed, None, None)
            .await
            .unwrap();

        let mut newest_delegate = rec("newest-delegate", "main", 1, "boot-1");
        newest_delegate.started_at = "2026-06-21T00:00:00Z".into();
        s.create(newest_delegate).await.unwrap();

        let mut latest_active_goal = rec("latest-goal", "main", 1, "boot-1");
        latest_active_goal.kind = TaskKind::Goal;
        latest_active_goal.started_at = "2026-06-19T00:00:00Z".into();
        insert_legacy_goal_without_extension(&s, latest_active_goal);

        let got = s
            .latest_active_goal_for_agent("main")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.id, "latest-goal");
        assert!(
            s.latest_active_goal_for_agent("other")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn latest_active_goal_for_context_filters_route_and_principal() {
        let s = SqliteTaskStore::new_in_memory().unwrap();

        let mut other_route_goal = rec("other-route", "main", 1, "boot-1");
        other_route_goal.kind = TaskKind::Goal;
        other_route_goal.originator_route = Some("route-b".into());
        other_route_goal.principal_id = Some("principal-a".into());
        other_route_goal.started_at = "2026-06-20T00:00:00Z".into();
        insert_legacy_goal_without_extension(&s, other_route_goal);

        let mut other_principal_goal = rec("other-principal", "main", 1, "boot-1");
        other_principal_goal.kind = TaskKind::Goal;
        other_principal_goal.originator_route = Some("route-a".into());
        other_principal_goal.principal_id = Some("principal-b".into());
        other_principal_goal.started_at = "2026-06-19T00:00:00Z".into();
        insert_legacy_goal_without_extension(&s, other_principal_goal);

        let mut wanted_goal = rec("wanted", "main", 1, "boot-1");
        wanted_goal.kind = TaskKind::Goal;
        wanted_goal.originator_route = Some("route-a".into());
        wanted_goal.principal_id = Some("principal-a".into());
        wanted_goal.started_at = "2026-06-18T00:00:00Z".into();
        insert_legacy_goal_without_extension(&s, wanted_goal);

        let got = s
            .latest_active_goal_for_context("main", Some("route-a"), Some("principal-a"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.id, "wanted");
        let got_id = s
            .latest_active_goal_id_for_context("main", Some("route-a"), Some("principal-a"))
            .await
            .unwrap();
        assert_eq!(got_id.as_deref(), Some("wanted"));
    }

    #[tokio::test]
    async fn latest_active_goal_breaks_started_at_ties_by_insert_order() {
        let s = SqliteTaskStore::new_in_memory().unwrap();

        let mut first_goal = rec("first-goal", "main", 1, "boot-1");
        first_goal.kind = TaskKind::Goal;
        first_goal.originator_route = Some("route-a".into());
        first_goal.principal_id = Some("principal-a".into());
        first_goal.started_at = "2026-06-19T00:00:00Z".into();
        insert_legacy_goal_without_extension(&s, first_goal);

        let mut second_goal = rec("second-goal", "main", 1, "boot-1");
        second_goal.kind = TaskKind::Goal;
        second_goal.originator_route = Some("route-b".into());
        second_goal.principal_id = Some("principal-b".into());
        second_goal.started_at = "2026-06-19T00:00:00Z".into();
        insert_legacy_goal_without_extension(&s, second_goal);

        let got = s
            .latest_active_goal_for_agent("main")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.id, "second-goal");

        let got = s
            .latest_active_goal_for_context("main", None, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.id, "second-goal");

        let got_id = s
            .latest_active_goal_id_for_context("main", None, None)
            .await
            .unwrap();
        assert_eq!(got_id.as_deref(), Some("second-goal"));
    }

    #[tokio::test]
    async fn latest_active_goal_for_context_ignores_unknown_status_candidate() {
        let s = SqliteTaskStore::new_in_memory().unwrap();

        let mut older_valid_goal = rec("older-valid-goal", "main", 1, "boot-1");
        older_valid_goal.kind = TaskKind::Goal;
        older_valid_goal.originator_route = Some("route-a".into());
        older_valid_goal.principal_id = Some("principal-a".into());
        older_valid_goal.started_at = "2026-06-19T00:00:00Z".into();
        insert_legacy_goal_without_extension(&s, older_valid_goal);

        let mut unreadable_newer_goal = rec("unreadable-newer-goal", "main", 1, "boot-1");
        unreadable_newer_goal.kind = TaskKind::Goal;
        unreadable_newer_goal.originator_route = Some("route-a".into());
        unreadable_newer_goal.principal_id = Some("principal-a".into());
        unreadable_newer_goal.started_at = "2026-06-20T00:00:00Z".into();
        insert_legacy_goal_without_extension(&s, unreadable_newer_goal);
        {
            let conn = s.conn.lock();
            conn.execute(
                "UPDATE tasks SET status = 'future_paused' WHERE id = ?1",
                params!["unreadable-newer-goal"],
            )
            .unwrap();
        }

        let got = s
            .latest_active_goal_for_context("main", Some("route-a"), Some("principal-a"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.id, "older-valid-goal");
        let got_id = s
            .latest_active_goal_id_for_context("main", Some("route-a"), Some("principal-a"))
            .await
            .unwrap();
        assert_eq!(got_id.as_deref(), Some("older-valid-goal"));
    }

    #[tokio::test]
    async fn latest_active_goal_for_agent_ignores_unknown_status_candidate() {
        let s = SqliteTaskStore::new_in_memory().unwrap();

        let mut older_valid_goal = rec("older-valid-goal", "main", 1, "boot-1");
        older_valid_goal.kind = TaskKind::Goal;
        older_valid_goal.originator_route = Some("route-valid".into());
        older_valid_goal.started_at = "2026-06-19T00:00:00Z".into();
        insert_legacy_goal_without_extension(&s, older_valid_goal);

        let mut unreadable_newer_goal = rec("unreadable-newer-goal", "main", 1, "boot-1");
        unreadable_newer_goal.kind = TaskKind::Goal;
        unreadable_newer_goal.started_at = "2026-06-20T00:00:00Z".into();
        insert_legacy_goal_without_extension(&s, unreadable_newer_goal);
        {
            let conn = s.conn.lock();
            conn.execute(
                "UPDATE tasks SET status = 'future_paused' WHERE id = ?1",
                params!["unreadable-newer-goal"],
            )
            .unwrap();
        }

        let got = s
            .latest_active_goal_for_agent("main")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.id, "older-valid-goal");
    }

    #[tokio::test]
    async fn stale_accounting_failure_only_fails_the_immediate_unsafe_pause() {
        for (status, epoch, accounting, pending, reason, expected) in [
            (
                TaskStatus::Paused,
                7,
                GoalAccountingState::OutcomeUnknown,
                false,
                GOAL_ACCOUNTING_OUTCOME_UNKNOWN_REASON,
                true,
            ),
            (
                TaskStatus::Paused,
                7,
                GoalAccountingState::Complete,
                false,
                GOAL_ACCOUNTING_OUTCOME_UNKNOWN_REASON,
                false,
            ),
            (
                TaskStatus::Paused,
                8,
                GoalAccountingState::OutcomeUnknown,
                false,
                GOAL_ACCOUNTING_OUTCOME_UNKNOWN_REASON,
                false,
            ),
            (
                TaskStatus::Cancelled,
                7,
                GoalAccountingState::OutcomeUnknown,
                false,
                GOAL_ACCOUNTING_OUTCOME_UNKNOWN_REASON,
                false,
            ),
            (
                TaskStatus::Paused,
                7,
                GoalAccountingState::OutcomeUnknown,
                false,
                "accounting_missing_or_invalid",
                true,
            ),
            (
                TaskStatus::Paused,
                7,
                GoalAccountingState::Complete,
                true,
                "accounting_missing_or_invalid",
                true,
            ),
            (
                TaskStatus::Paused,
                7,
                GoalAccountingState::Complete,
                false,
                "accounting_missing_or_invalid",
                false,
            ),
            (
                TaskStatus::Paused,
                8,
                GoalAccountingState::Invalid,
                false,
                "accounting_missing_or_invalid",
                false,
            ),
            (
                TaskStatus::Cancelled,
                7,
                GoalAccountingState::Missing,
                false,
                "accounting_missing_or_invalid",
                false,
            ),
            (
                TaskStatus::Paused,
                7,
                GoalAccountingState::Invalid,
                false,
                "provider_error",
                false,
            ),
        ] {
            let store = SqliteTaskStore::new_in_memory().unwrap();
            let mut task = rec("race-goal", "main", 1, "boot-1");
            task.kind = TaskKind::Goal;
            task.status = status;
            task.session_id = Some("session-1".into());
            task.execution_epoch = epoch;
            {
                let conn = store.conn.lock();
                insert_task_record(&conn, task).unwrap();
                insert_goal_task_record(
                    &conn,
                    GoalTaskRecord {
                        task_id: "race-goal".into(),
                        accounting_state: accounting,
                        pending_call_id: pending.then(|| "call-1".into()),
                        pending_call_epoch: pending.then_some(6),
                        ..GoalTaskRecord::default()
                    },
                )
                .unwrap();
            }
            let result = store
                .finish_session_goal(
                    "race-goal",
                    "session-1",
                    6,
                    TaskStatus::Failed,
                    Some(reason.into()),
                )
                .await
                .unwrap();
            assert_eq!(result == GoalTransitionResult::Applied, expected);
            assert_eq!(
                store.get("race-goal").await.unwrap().unwrap().status,
                if expected { TaskStatus::Failed } else { status },
            );
        }
    }

    #[tokio::test]
    async fn goal_task_extension_roundtrips_without_duplicating_lifecycle() {
        let s = SqliteTaskStore::new_in_memory().unwrap();
        let mut task = rec("goal-1", "main", 1, "boot-1");
        task.kind = TaskKind::Goal;
        task.status = TaskStatus::Paused;
        insert_legacy_goal(
            &s,
            task,
            GoalTaskRecord {
                task_id: "goal-1".into(),
                objective: "ship goal mode".into(),
                effective_token_limit: Some(10_000),
                effective_cost_limit_usd: Some(1.25),
                pause_reason: Some(GoalPauseReason::NeedsUserInput),
                pause_description: Some("waiting for operator".into()),
                blockers: vec![GoalBlocker {
                    input_revision: None,
                    kind: GoalBlockerKind::NeedsUserInput,
                    message: "Need operator answer".into(),
                    payload: Some(serde_json::json!({"question": "continue?"})),
                }],
                ..GoalTaskRecord::default()
            },
        );

        let task = s.get("goal-1").await.unwrap().unwrap();
        let goal = s.get_goal_task("goal-1").await.unwrap().unwrap();

        assert_eq!(task.kind, TaskKind::Goal);
        assert_eq!(task.status, TaskStatus::Paused);
        assert_eq!(goal.task_id, task.id);
        assert_eq!(goal.objective, "ship goal mode");
        assert_eq!(goal.effective_token_limit, Some(10_000));
        assert_eq!(goal.effective_cost_limit_usd, Some(1.25));
        assert_eq!(goal.pause_reason, Some(GoalPauseReason::NeedsUserInput));
        assert_eq!(
            goal.pause_description.as_deref(),
            Some("waiting for operator")
        );
        assert_eq!(goal.blockers.len(), 1);

        s.update_goal_limits("goal-1", Some(20_000), None)
            .await
            .unwrap();
        let limited = s.get_goal_task("goal-1").await.unwrap().unwrap();
        assert_eq!(limited.effective_token_limit, Some(20_000));
        assert_eq!(limited.effective_cost_limit_usd, None);
        assert_eq!(
            limited.objective, "ship goal mode",
            "budget updates must not duplicate or rewrite objective state"
        );

        s.update_goal_pause("goal-1", None).await.unwrap();
        let resumed = s.get_goal_task("goal-1").await.unwrap().unwrap();
        assert!(resumed.pause_reason.is_none());
        assert!(resumed.pause_description.is_none());
        assert!(resumed.blockers.is_empty());
    }

    #[tokio::test]
    async fn goal_task_requires_canonical_goal_task_record() {
        let s = SqliteTaskStore::new_in_memory().unwrap();
        let err = {
            let conn = s.conn.lock();
            insert_goal_task_record(
                &conn,
                GoalTaskRecord {
                    task_id: "missing".into(),
                    objective: "orphan objective".into(),
                    effective_token_limit: None,
                    effective_cost_limit_usd: None,
                    pause_reason: None,
                    pause_description: None,
                    blockers: Vec::new(),
                    ..GoalTaskRecord::default()
                },
            )
        }
        .unwrap_err();

        assert!(format!("{err:#}").contains("TaskKind::Goal"));
    }

    #[tokio::test]
    async fn goal_task_extension_rejects_non_goal_task_record() {
        let s = SqliteTaskStore::new_in_memory().unwrap();
        s.create(rec("delegate-1", "main", 1, "boot-1"))
            .await
            .unwrap();

        let err = {
            let conn = s.conn.lock();
            insert_goal_task_record(
                &conn,
                GoalTaskRecord {
                    task_id: "delegate-1".into(),
                    objective: "must not attach to a delegate".into(),
                    effective_token_limit: None,
                    effective_cost_limit_usd: None,
                    pause_reason: None,
                    pause_description: None,
                    blockers: Vec::new(),
                    ..GoalTaskRecord::default()
                },
            )
        }
        .unwrap_err();

        assert!(format!("{err:#}").contains("TaskKind::Goal"));
    }

    #[tokio::test]
    async fn update_goal_limits_rejects_invalid_effective_limits() {
        let s = SqliteTaskStore::new_in_memory().unwrap();
        let mut task = rec("goal-limit-validation", "main", 1, "boot-1");
        task.kind = TaskKind::Goal;
        insert_legacy_goal(
            &s,
            task,
            goal_record("goal-limit-validation", "validate limits"),
        );

        let err = s
            .update_goal_limits("goal-limit-validation", Some(i64::MAX as u64 + 1), None)
            .await
            .expect_err("token limit outside SQLite INTEGER domain must fail");
        assert!(format!("{err:#}").contains("SQLite INTEGER domain"));

        for invalid in [-1.0, f64::INFINITY, f64::NAN] {
            let err = s
                .update_goal_limits("goal-limit-validation", None, Some(invalid))
                .await
                .expect_err("invalid cost limit must fail before SQLite bind");
            assert!(format!("{err:#}").contains("non-negative finite"));
        }
    }

    #[tokio::test]
    async fn sqlite_rejects_invalid_effective_limit_rows() {
        let s = SqliteTaskStore::new_in_memory().unwrap();
        let mut task = rec("goal-sqlite-limit-validation", "main", 1, "boot-1");
        task.kind = TaskKind::Goal;
        insert_legacy_goal(
            &s,
            task,
            goal_record("goal-sqlite-limit-validation", "validate SQLite limits"),
        );

        let conn = s.conn.lock();
        let err = conn
            .execute(
                "UPDATE goal_tasks
                    SET effective_token_limit = -1
                  WHERE task_id = ?1",
                params!["goal-sqlite-limit-validation"],
            )
            .expect_err("SQLite must reject negative token limits");
        assert!(format!("{err:#}").contains("non-negative finite"));

        let err = conn
            .execute(
                "UPDATE goal_tasks
                    SET effective_cost_limit_usd = -0.01
                  WHERE task_id = ?1",
                params!["goal-sqlite-limit-validation"],
            )
            .expect_err("SQLite must reject negative cost limits");
        assert!(format!("{err:#}").contains("non-negative finite"));

        let err = conn
            .execute(
                "UPDATE goal_tasks
                    SET effective_cost_limit_usd = 1e999
                  WHERE task_id = ?1",
                params!["goal-sqlite-limit-validation"],
            )
            .expect_err("SQLite must reject non-finite cost limits");
        assert!(format!("{err:#}").contains("non-negative finite"));
    }

    #[tokio::test]
    async fn get_goal_task_rejects_legacy_negative_token_limit() {
        let s = SqliteTaskStore::new_in_memory().unwrap();
        let mut task = rec("goal-corrupt-limit", "main", 1, "boot-1");
        task.kind = TaskKind::Goal;
        insert_legacy_goal(
            &s,
            task,
            goal_record("goal-corrupt-limit", "reject legacy corrupt limit"),
        );

        {
            let conn = s.conn.lock();
            conn.execute("DROP TRIGGER trg_goal_tasks_effective_limits_update", [])
                .unwrap();
            conn.execute(
                "UPDATE goal_tasks
                    SET effective_token_limit = -1
                  WHERE task_id = ?1",
                params!["goal-corrupt-limit"],
            )
            .unwrap();
        }

        let err = s
            .get_goal_task("goal-corrupt-limit")
            .await
            .expect_err("legacy negative token limits must not inflate to u64");
        assert!(format!("{err:#}").contains("get goal task"));
    }

    #[tokio::test]
    async fn ask_user_selection_survives_reopen_and_resumes_once() {
        let directory = tempfile::tempdir().unwrap();
        let session = "rpc_input";
        let id = "goal-input";
        let store = SqliteTaskStore::new(directory.path()).unwrap();
        let mut task = rec(id, "main", 1, "boot-1");
        task.kind = TaskKind::Goal;
        task.session_id = Some(session.to_owned());
        task.execution_epoch = 1;
        let applied = GoalTransitionResult::Applied;
        assert_eq!(
            store
                .create_or_replace_session_goal(task, goal_record(id, "Reconcile the plan"))
                .await
                .unwrap(),
            applied
        );
        let request = uuid::Uuid::new_v4().to_string();
        let pause = GoalPauseState {
            reason: GoalPauseReason::NeedsUserInput,
            description: None,
            blockers: vec![GoalBlocker {
                kind: GoalBlockerKind::NeedsUserInput,
                message: "Waiting".into(),
                input_revision: Some(1),
                payload: Some(
                    serde_json::json!({"request_id": request, "question":"Amend?", "choices":["Yes","No"]}),
                ),
            }],
        };
        assert_eq!(
            store
                .pause_session_goal(id, session, 1, pause.clone())
                .await
                .unwrap(),
            applied
        );
        drop(store);
        let store = SqliteTaskStore::new(directory.path()).unwrap();
        let select = |epoch, pair| {
            store.resume_session_goal_with_input(id, session, epoch, 1, "boot-2", pair)
        };
        let stale = GoalTransitionResult::Stale;
        assert_eq!(select(2, ("old", "Yes")).await.unwrap(), stale);
        assert_eq!(select(2, (request.as_str(), "Other")).await.unwrap(), stale);
        assert_eq!(select(2, (request.as_str(), "Yes")).await.unwrap(), applied);
        assert_eq!(select(2, (request.as_str(), "Yes")).await.unwrap(), stale);
        assert!(
            store
                .get_goal_task(id)
                .await
                .unwrap()
                .unwrap()
                .blockers
                .is_empty()
        );
        assert_eq!(
            store
                .pause_session_goal(id, session, 3, pause)
                .await
                .unwrap(),
            applied
        );
        assert_eq!(
            store
                .update_session_goal_objective(id, session, None, 4, 1, "Revised")
                .await
                .unwrap(),
            applied
        );
        assert_eq!(select(4, (request.as_str(), "Yes")).await.unwrap(), stale);
        assert_eq!(
            store
                .resume_session_goal(id, session, 4, 1, "boot-2")
                .await
                .unwrap(),
            applied
        );
    }

    #[tokio::test]
    async fn local_stop_pause_cannot_commit_over_pending_tool_work() {
        let store = SqliteTaskStore::new_in_memory().unwrap();
        let mut task = rec("goal-local-stop", "main", 1, "boot-1");
        task.kind = TaskKind::Goal;
        let session = "rpc_local-stop";
        let epoch = 1;
        task.session_id = Some(session.to_owned());
        task.execution_epoch = epoch;
        assert_eq!(
            store
                .create_or_replace_session_goal(
                    task,
                    goal_record("goal-local-stop", "complete the paired tool work"),
                )
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        let pause = || GoalPauseState {
            reason: GoalPauseReason::IdenticalToolOutput,
            description: None,
            blockers: Vec::new(),
        };
        assert_eq!(
            store
                .admit_pending_tool_batch("goal-local-stop", session, epoch, "batch")
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        assert_eq!(
            store
                .pause_session_goal("goal-local-stop", session, epoch, pause())
                .await
                .unwrap(),
            GoalTransitionResult::Stale
        );
        assert_eq!(
            store
                .settle_pending_tool_batch("goal-local-stop", session, epoch, "batch")
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        assert_eq!(
            store
                .pause_session_goal("goal-local-stop", session, epoch, pause())
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
    }

    #[tokio::test]
    async fn turn_timeout_pause_requires_a_clean_accounting_and_tool_boundary() {
        let store = SqliteTaskStore::new_in_memory().unwrap();
        let (id, session, epoch) = ("goal-deadline", "rpc_deadline", 1);
        create_policy_goal(&store, id, session).await;
        let pause = || {
            store.pause_session_goal(
                id,
                session,
                epoch,
                GoalPauseState {
                    reason: GoalPauseReason::TurnTimeout,
                    description: None,
                    blockers: Vec::new(),
                },
            )
        };

        assert_eq!(
            store
                .admit_pending_operation(id, session, epoch, "request")
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        assert_eq!(pause().await.unwrap(), GoalTransitionResult::Stale);
        assert_eq!(
            store
                .settle_pending_operation(
                    id,
                    session,
                    epoch,
                    "request",
                    GoalAccountingState::Missing
                )
                .await
                .unwrap(),
            GoalTransitionResult::Applied,
        );
        assert_eq!(pause().await.unwrap(), GoalTransitionResult::Stale);
        {
            // Isolate the tool predicate on a clean fixture without pretending
            // that an actual missing-usage operation can be retried.
            let conn = store.conn.lock();
            conn.execute(
                "UPDATE goal_tasks SET accounting_state = 'complete' WHERE task_id = ?1",
                params![id],
            )
            .unwrap();
        }
        assert_eq!(
            store
                .admit_pending_tool_batch(id, session, epoch, "batch")
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        assert_eq!(pause().await.unwrap(), GoalTransitionResult::Stale);
        assert_eq!(
            store
                .settle_pending_tool_batch(id, session, epoch, "batch")
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        assert_eq!(pause().await.unwrap(), GoalTransitionResult::Applied);
        let goal = store.get_goal_task(id).await.unwrap().unwrap();
        assert_eq!(goal.pause_reason, Some(GoalPauseReason::TurnTimeout));
    }

    #[tokio::test]
    async fn goal_extension_updates_reject_missing_goal_rows() {
        let s = SqliteTaskStore::new_in_memory().unwrap();
        let mut task = rec("goal-without-extension", "main", 1, "boot-1");
        task.kind = TaskKind::Goal;
        insert_legacy_goal_without_extension(&s, task);

        let err = s
            .update_goal_limits("goal-without-extension", Some(100), None)
            .await
            .expect_err("limit updates must reject missing goal extension rows");
        assert!(format!("{err:#}").contains("goal extension"));

        let err = s
            .update_goal_pause(
                "goal-without-extension",
                Some(GoalPauseState {
                    reason: GoalPauseReason::NeedsUserInput,
                    description: None,
                    blockers: Vec::new(),
                }),
            )
            .await
            .expect_err("pause updates must reject missing goal extension rows");
        assert!(format!("{err:#}").contains("goal extension"));
    }

    #[tokio::test]
    async fn continuation_context_requires_goal_extension_row() {
        let s = SqliteTaskStore::new_in_memory().unwrap();
        s.create(rec("delegate-context", "main", 1, "boot-1"))
            .await
            .unwrap();

        let err = s
            .set_continuation_context("delegate-context", Some(continuation_context()))
            .await
            .expect_err("continuation context must reject non-goal tasks");
        assert!(format!("{err:#}").contains("goal extension"));

        let err = s
            .get_continuation_context("delegate-context")
            .await
            .expect_err("continuation context reads must reject non-goal tasks");
        assert!(format!("{err:#}").contains("goal extension"));

        let conn = s.conn.lock();
        let err = conn
            .execute(
                "INSERT INTO task_continuation_contexts (task_id, context_json)
                    VALUES (?1, ?2)",
                params![
                    "delegate-context",
                    continuation_context_to_db(&continuation_context()).unwrap()
                ],
            )
            .expect_err("SQLite must reject continuation contexts for non-goal tasks");
        assert!(format!("{err:#}").contains("goal task"));
    }

    #[tokio::test]
    async fn unowned_session_disposal_deletes_clean_and_pending_goal_control_state() {
        for (task_id, session_id, pending) in [
            ("goal-dispose-clean", "rpc_dispose_clean", false),
            ("goal-dispose-pending", "rpc_dispose_pending", true),
        ] {
            let store = SqliteTaskStore::new_in_memory().unwrap();
            let mut task = rec(task_id, "main", 1, "boot-1");
            task.kind = TaskKind::Goal;
            task.session_id = Some(session_id.to_owned());
            let goal = goal_record(task_id, "complete the task");
            assert_eq!(
                store
                    .create_or_replace_session_goal(task, goal)
                    .await
                    .unwrap(),
                GoalTransitionResult::Applied
            );
            if pending {
                assert_eq!(
                    store
                        .admit_pending_operation(task_id, session_id, 1, "pending-op")
                        .await
                        .unwrap(),
                    GoalTransitionResult::Applied
                );
            }

            assert_eq!(
                dispose_unowned_session_goal(&store, session_id)
                    .await
                    .unwrap(),
                GoalTransitionResult::Applied
            );
            assert!(
                store
                    .current_goal_for_session(session_id)
                    .await
                    .unwrap()
                    .is_none(),
                "durable Goal control state must not outlive its disposed session"
            );
        }
    }

    #[tokio::test]
    async fn policy_revocation_is_atomic_and_epoch_guarded() {
        let store = SqliteTaskStore::new_in_memory().unwrap();
        for (task_id, session_id) in [
            ("policy-goal-a", "policy-session-a"),
            ("policy-goal-b", "policy-session-b"),
        ] {
            let mut task = rec(task_id, "main", 1, "boot-1");
            task.kind = TaskKind::Goal;
            task.session_id = Some(session_id.to_owned());
            assert_eq!(
                store
                    .create_or_replace_session_goal(task, goal_record(task_id, "finish work"))
                    .await
                    .unwrap(),
                GoalTransitionResult::Applied
            );
        }

        let stale_targets = store
            .list_nonterminal_session_goals()
            .await
            .unwrap()
            .into_iter()
            .map(|task| GoalPolicyTarget {
                task_id: task.id,
                session_id: task.session_id.expect("session-bound Goal"),
                execution_epoch: task.execution_epoch,
            })
            .collect::<Vec<_>>();
        assert_eq!(stale_targets.len(), 2);

        assert_eq!(
            store
                .pause_session_goal(
                    "policy-goal-b",
                    "policy-session-b",
                    1,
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
        assert_eq!(
            store.cancel_policy_targets(&stale_targets).await.unwrap(),
            GoalTransitionResult::Stale,
            "a stale target must roll back every earlier cancellation in the set"
        );
        assert_eq!(
            store.get("policy-goal-a").await.unwrap().unwrap().status,
            TaskStatus::Running,
            "the earlier target must remain untouched after the atomic rollback"
        );

        let fresh_targets = store
            .list_nonterminal_session_goals()
            .await
            .unwrap()
            .into_iter()
            .map(|task| GoalPolicyTarget {
                task_id: task.id,
                session_id: task.session_id.expect("session-bound Goal"),
                execution_epoch: task.execution_epoch,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            store.cancel_policy_targets(&fresh_targets).await.unwrap(),
            GoalTransitionResult::Applied
        );
        for task_id in ["policy-goal-a", "policy-goal-b"] {
            let task = store.get(task_id).await.unwrap().unwrap();
            assert_eq!(task.status, TaskStatus::Cancelled);
            assert_eq!(
                store
                    .terminal_reason_for_session_goal(task_id, task.session_id.as_deref().unwrap(),)
                    .await
                    .unwrap()
                    .as_deref(),
                Some("policy_revoked")
            );
        }
    }

    #[tokio::test]
    async fn policy_reload_uses_shared_classifier_and_keeps_revocation_durable() {
        let store = SqliteTaskStore::new_in_memory().unwrap();
        let mut task = rec("policy-classifier-goal", "main", 1, "boot-1");
        task.kind = TaskKind::Goal;
        task.originator_route = Some("zerocode:local-session".into());
        task.session_id = Some("rpc_policy_classifier".into());
        assert_eq!(
            store
                .create_or_replace_session_goal(
                    task,
                    goal_record("policy-classifier-goal", "finish the task"),
                )
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );

        let mut successor = zeroclaw_config::schema::Config::default();
        successor.goal.enabled = false;
        let policy = zeroclaw_goal::control::GoalPolicySnapshot::from_config(&successor);
        assert_eq!(
            zeroclaw_goal::control::revoke_goals_under_policy(&store, &policy)
                .await
                .unwrap(),
            vec![(
                GoalPolicyTarget {
                    task_id: "policy-classifier-goal".into(),
                    session_id: "rpc_policy_classifier".into(),
                    execution_epoch: 1,
                },
                zeroclaw_goal::control::GoalPolicyRevocation::GoalModeDisabled,
            )]
        );

        let cancelled = store.get("policy-classifier-goal").await.unwrap().unwrap();
        assert_eq!(cancelled.status, TaskStatus::Cancelled);
        assert_eq!(cancelled.execution_epoch, 2);
        assert_eq!(
            store
                .terminal_reason_for_session_goal(
                    "policy-classifier-goal",
                    "rpc_policy_classifier",
                )
                .await
                .unwrap()
                .as_deref(),
            Some("policy_revoked")
        );
        assert_eq!(
            store
                .resume_session_goal(
                    "policy-classifier-goal",
                    "rpc_policy_classifier",
                    2,
                    1,
                    "replacement-boot",
                )
                .await
                .unwrap(),
            GoalTransitionResult::Stale,
            "a later policy expansion must not revive a cancelled Goal"
        );
    }

    #[tokio::test]
    async fn policy_enumeration_fails_closed_on_an_unreadable_goal_row() {
        let store = SqliteTaskStore::new_in_memory().unwrap();
        let mut task = rec("unreadable-policy-goal", "main", 1, "boot-1");
        task.kind = TaskKind::Goal;
        task.session_id = Some("policy-session".to_owned());
        assert_eq!(
            store
                .create_or_replace_session_goal(
                    task,
                    goal_record("unreadable-policy-goal", "finish work"),
                )
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        {
            let conn = store.conn.lock();
            conn.execute(
                "UPDATE tasks SET owner_pid = 'not-an-integer' WHERE id = ?1",
                params!["unreadable-policy-goal"],
            )
            .unwrap();
        }

        assert!(
            store.list_nonterminal_session_goals().await.is_err(),
            "a policy cutover must stop rather than silently leave an unreadable Goal active"
        );
    }

    fn policy_target(task_id: &str, session_id: &str, execution_epoch: i64) -> GoalPolicyTarget {
        GoalPolicyTarget {
            task_id: task_id.to_owned(),
            session_id: session_id.to_owned(),
            execution_epoch,
        }
    }

    async fn create_policy_goal(store: &SqliteTaskStore, task_id: &str, session_id: &str) {
        let mut task = rec(task_id, "main", 1, "boot-policy");
        task.kind = TaskKind::Goal;
        task.session_id = Some(session_id.to_owned());
        assert_eq!(
            store
                .create_or_replace_session_goal(task, goal_record(task_id, "preserve this goal"))
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
    }

    #[tokio::test]
    async fn policy_revocation_rolls_back_second_sql_update_and_reopens_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let store = SqliteTaskStore::new(directory.path()).unwrap();
        create_policy_goal(&store, "policy-rollback-a", "policy-rollback-session-a").await;
        create_policy_goal(&store, "policy-rollback-b", "policy-rollback-session-b").await;
        {
            let conn = store.conn.lock();
            conn.execute_batch(
                "CREATE TRIGGER fail_second_policy_revocation
                 BEFORE UPDATE OF status ON tasks
                 WHEN OLD.id = 'policy-rollback-b'
                 BEGIN SELECT RAISE(ABORT, 'injected second policy update failure'); END;",
            )
            .unwrap();
        }

        let error = store
            .cancel_policy_targets(&[
                policy_target("policy-rollback-a", "policy-rollback-session-a", 1),
                policy_target("policy-rollback-b", "policy-rollback-session-b", 1),
            ])
            .await
            .expect_err("second update trigger must fail the batch");
        assert!(format!("{error:#}").contains("injected second policy update failure"));
        drop(store);

        let reopened = SqliteTaskStore::new(directory.path()).unwrap();
        for task_id in ["policy-rollback-a", "policy-rollback-b"] {
            let row = reopened.get(task_id).await.unwrap().unwrap();
            assert_eq!(row.status, TaskStatus::Running);
            assert_eq!(row.execution_epoch, 1);
            assert_eq!(row.finished_at, None);
        }
    }

    #[tokio::test]
    async fn policy_revocation_validates_whole_batch_and_cancels_exact_rows() {
        let directory = tempfile::tempdir().unwrap();
        let store = SqliteTaskStore::new(directory.path()).unwrap();
        create_policy_goal(&store, "policy-exact-a", "policy-exact-session-a").await;
        create_policy_goal(&store, "policy-exact-b", "policy-exact-session-b").await;
        let ordinary = rec("policy-exact-ordinary", "main", 1, "boot-policy");
        store.create(ordinary).await.unwrap();
        create_policy_goal(&store, "policy-exact-unselected", "policy-exact-session-c").await;

        let invalid_batches = [
            vec![
                policy_target("policy-exact-a", "policy-exact-session-a", 1),
                policy_target("policy-exact-a", "other-session", 2),
            ],
            vec![policy_target(
                "policy-exact-a",
                " policy-exact-session-a",
                1,
            )],
            vec![policy_target("policy-exact-a", "policy-exact-session-a", 0)],
        ];
        for targets in invalid_batches {
            assert!(store.cancel_policy_targets(&targets).await.is_err());
            for task_id in ["policy-exact-a", "policy-exact-b"] {
                let row = store.get(task_id).await.unwrap().unwrap();
                assert_eq!(row.status, TaskStatus::Running);
                assert_eq!(row.execution_epoch, 1);
            }
        }
        assert_eq!(
            store
                .cancel_policy_targets(&[policy_target(
                    "policy-exact-missing",
                    "missing-session",
                    1
                )])
                .await
                .unwrap(),
            GoalTransitionResult::Missing
        );
        assert_eq!(
            store
                .cancel_policy_targets(&[
                    policy_target("policy-exact-a", "policy-exact-session-a", 1),
                    policy_target("policy-exact-missing", "missing-session", 1),
                ])
                .await
                .unwrap(),
            GoalTransitionResult::Missing
        );
        for task_id in ["policy-exact-a", "policy-exact-b"] {
            let row = store.get(task_id).await.unwrap().unwrap();
            assert_eq!(row.status, TaskStatus::Running);
            assert_eq!(row.execution_epoch, 1);
        }
        assert_eq!(
            store
                .cancel_policy_targets(&[policy_target("policy-exact-a", "wrong-session", 1)])
                .await
                .unwrap(),
            GoalTransitionResult::Stale
        );
        for task_id in ["policy-exact-a", "policy-exact-b"] {
            let row = store.get(task_id).await.unwrap().unwrap();
            assert_eq!(row.status, TaskStatus::Running);
            assert_eq!(row.execution_epoch, 1);
        }
        assert_eq!(
            store
                .cancel_policy_targets(&[
                    policy_target("policy-exact-a", "policy-exact-session-a", 1),
                    policy_target("policy-exact-b", "policy-exact-session-b", 1),
                ])
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        drop(store);

        let reopened = SqliteTaskStore::new(directory.path()).unwrap();
        for task_id in ["policy-exact-a", "policy-exact-b"] {
            let row = reopened.get(task_id).await.unwrap().unwrap();
            assert_eq!(row.status, TaskStatus::Cancelled);
            assert_eq!(
                reopened
                    .terminal_reason_for_session_goal(task_id, row.session_id.as_deref().unwrap())
                    .await
                    .unwrap()
                    .as_deref(),
                Some("policy_revoked")
            );
            assert_eq!(row.execution_epoch, 2);
            assert!(row.finished_at.is_some());
        }
        for task_id in ["policy-exact-unselected", "policy-exact-ordinary"] {
            assert_eq!(
                reopened.get(task_id).await.unwrap().unwrap().status,
                TaskStatus::Running
            );
        }
    }

    #[tokio::test]
    async fn policy_revocation_serializes_with_dispatch_without_partial_batch() {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        let directory = tempfile::tempdir().unwrap();
        let store = SqliteTaskStore::new(directory.path()).unwrap();
        let operations = [
            ("policy-a", "session-a", "op-a"),
            ("policy-z", "session-z", "op-z"),
        ];
        for (task, session, operation) in operations {
            create_policy_goal(&store, task, session).await;
            assert_eq!(
                store
                    .admit_pending_operation(task, session, 1, operation)
                    .await
                    .unwrap(),
                GoalTransitionResult::Applied
            );
        }

        let dispatch_start = store
            .begin_operation_dispatch("policy-z", "session-z", 1, "op-z")
            .await
            .unwrap()
            .unwrap();
        let targets = [
            policy_target("policy-a", "session-a", 1),
            policy_target("policy-z", "session-z", 1),
        ];
        let mut revoke = std::pin::pin!(store.cancel_policy_targets(&targets));
        let first_poll = poll_fn(|cx| Poll::Ready(revoke.as_mut().poll(cx))).await;
        assert!(first_poll.is_pending());
        for task in ["policy-a", "policy-z"] {
            assert_eq!(
                store.get(task).await.unwrap().unwrap().status,
                TaskStatus::Running
            );
        }

        // Dispatch has crossed its entry boundary; completion can settle
        // after the batch commits, without keeping either session gate.
        drop(dispatch_start);
        assert_eq!(revoke.await.unwrap(), GoalTransitionResult::Applied);
        for (task, session, operation) in operations {
            let row = store.get(task).await.unwrap().unwrap();
            assert_eq!(row.status, TaskStatus::Cancelled);
            assert_eq!(row.execution_epoch, 2);
            assert!(
                store
                    .begin_operation_dispatch(task, session, 1, operation)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        assert_eq!(
            store
                .settle_pending_operation(
                    "policy-z",
                    "session-z",
                    1,
                    "op-z",
                    GoalAccountingState::Complete
                )
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
    }

    #[tokio::test]
    async fn policy_revocation_preserves_pending_operation_and_settles_its_marker() {
        let directory = tempfile::tempdir().unwrap();
        let store = SqliteTaskStore::new(directory.path()).unwrap();
        create_policy_goal(&store, "policy-retain", "policy-retain-session").await;
        assert_eq!(
            store
                .admit_pending_operation("policy-retain", "policy-retain-session", 1, "op-1")
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        {
            let conn = store.conn.lock();
            conn.execute(
                "UPDATE goal_tasks SET blockers_json = ?2 WHERE task_id = ?1",
                params![
                    "policy-retain",
                    r#"[{"kind":"needs_user_input","message":"opaque","payload":{"token":"keep"}}]"#
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO goal_control_intents
                    (intent_id, session_id, task_id, expected_epoch, predecessor_task_id,
                     kind, owner_pid, owner_boot_id, created_at, state, outcome_reason)
                 VALUES ('audit-policy-retain', 'policy-retain-session', 'policy-retain',
                         1, NULL, 'pause', 1, 'boot-policy', 'now', 'pending', NULL)",
                [],
            )
            .unwrap();
        }
        assert_eq!(
            store
                .cancel_policy_targets(&[policy_target(
                    "policy-retain",
                    "policy-retain-session",
                    1,
                )])
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        let extension = store.get_goal_task("policy-retain").await.unwrap().unwrap();
        assert_eq!(extension.pending_call_id.as_deref(), Some("op-1"));
        assert_eq!(extension.pending_call_epoch, Some(1));
        assert_eq!(extension.accounting_state, GoalAccountingState::Complete);
        assert_eq!(extension.blockers.len(), 1);
        assert_eq!(
            extension.blockers[0].payload.as_ref().unwrap()["token"],
            "keep"
        );
        assert_eq!(
            store
                .settle_pending_operation(
                    "policy-retain",
                    "policy-retain-session",
                    1,
                    "op-1",
                    GoalAccountingState::Complete,
                )
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        drop(store);

        let reopened = SqliteTaskStore::new(directory.path()).unwrap();
        let row = reopened.get("policy-retain").await.unwrap().unwrap();
        assert_eq!(row.status, TaskStatus::Cancelled);
        assert_eq!(row.execution_epoch, 2);
        let reopened_extension = reopened
            .get_goal_task("policy-retain")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reopened_extension.pending_call_id, None);
        assert_eq!(reopened_extension.pending_call_epoch, None);
        assert_eq!(
            reopened_extension.accounting_state,
            GoalAccountingState::Complete
        );
        assert_eq!(reopened_extension.blockers.len(), 1);
        assert_eq!(
            reopened_extension.blockers[0].payload.as_ref().unwrap()["token"],
            "keep"
        );
        let conn = reopened.conn.lock();
        let intent_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM goal_control_intents WHERE intent_id = 'audit-policy-retain'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(intent_count, 1);
    }

    #[tokio::test]
    async fn policy_enumeration_includes_null_and_blank_sessions_and_rejects_malformed_rows() {
        let store = SqliteTaskStore::new_in_memory().unwrap();
        create_policy_goal(&store, "policy-null-session", "policy-null-session-old").await;
        create_policy_goal(&store, "policy-blank-session", "policy-blank-session-old").await;
        {
            let conn = store.conn.lock();
            conn.execute_batch(
                "DROP TRIGGER IF EXISTS trg_goal_tasks_session_immutable;
                 DROP TRIGGER IF EXISTS trg_goal_tasks_require_session_update;",
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET session_id = NULL WHERE id = 'policy-null-session'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET session_id = '   ' WHERE id = 'policy-blank-session'",
                [],
            )
            .unwrap();
        }
        let rows = store.list_nonterminal_session_goals().await.unwrap();
        assert_eq!(
            rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            ["policy-null-session", "policy-blank-session"]
        );
        assert_eq!(rows[0].session_id, None);
        assert_eq!(rows[1].session_id.as_deref(), Some("   "));

        {
            let conn = store.conn.lock();
            conn.execute_batch(
                "DROP TRIGGER IF EXISTS trg_goal_tasks_require_epoch_update;
                 UPDATE tasks SET execution_epoch = 'malformed'
                  WHERE id = 'policy-null-session';",
            )
            .unwrap();
        }
        assert!(
            store.list_nonterminal_session_goals().await.is_err(),
            "an unreadable required field must refuse policy classification, not hide the row"
        );
    }

    #[tokio::test]
    async fn policy_revocation_saturates_maximum_epoch_without_reviving() {
        let directory = tempfile::tempdir().unwrap();
        let store = SqliteTaskStore::new(directory.path()).unwrap();
        create_policy_goal(&store, "policy-max-epoch", "policy-max-session").await;
        {
            let conn = store.conn.lock();
            conn.execute(
                "UPDATE tasks SET execution_epoch = ?2 WHERE id = ?1",
                params!["policy-max-epoch", i64::MAX],
            )
            .unwrap();
        }
        assert_eq!(
            store
                .cancel_policy_targets(&[policy_target(
                    "policy-max-epoch",
                    "policy-max-session",
                    i64::MAX,
                )])
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        drop(store);

        let reopened = SqliteTaskStore::new(directory.path()).unwrap();
        let cancelled = reopened.get("policy-max-epoch").await.unwrap().unwrap();
        assert_eq!(cancelled.status, TaskStatus::Cancelled);
        assert_eq!(cancelled.execution_epoch, i64::MAX);
        assert_eq!(
            reopened
                .resume_session_goal(
                    "policy-max-epoch",
                    "policy-max-session",
                    i64::MAX,
                    2,
                    "boot-next",
                )
                .await
                .unwrap(),
            GoalTransitionResult::Stale
        );
    }
}
