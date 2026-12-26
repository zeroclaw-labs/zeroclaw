//! Durable SQLite-backed [`SopRunStore`].

use std::path::Path;
use std::sync::{Arc, Mutex};

use chrono::{Duration, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::model::{
    ClaimToken, PersistedRun, ProposalRecord, ProposalStatus, RetentionPolicy, SopEventRecord,
};
use super::{RETAINED_TERMINAL_ROLLBACK_HOLDER, SopRunStore, StoreError, pending_capacity_member};

/// Default claim lease. The concurrency tick renews via `heartbeat_claim`;
/// the reaper reclaims claims past this without a heartbeat.
const DEFAULT_CLAIM_LEASE_SECS: i64 = 3600;

const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA busy_timeout = 5000;
CREATE TABLE IF NOT EXISTS sop_runs (
    run_id           TEXT PRIMARY KEY,
    revision         INTEGER NOT NULL,
    terminal         INTEGER NOT NULL DEFAULT 0,
    last_progress_at TEXT,
    json             TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_sop_runs_terminal ON sop_runs(terminal);
CREATE TRIGGER IF NOT EXISTS trg_sop_runs_keep_terminal
BEFORE UPDATE OF terminal ON sop_runs
WHEN OLD.terminal = 1 AND NEW.terminal = 0
BEGIN
    SELECT RAISE(ABORT, 'a terminal SOP run cannot be reopened');
END;
CREATE TABLE IF NOT EXISTS sop_events (
    seq     INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id  TEXT NOT NULL,
    ts      TEXT NOT NULL,
    kind    TEXT NOT NULL,
    actor   TEXT,
    reason  TEXT,
    payload TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_sop_events_run ON sop_events(run_id);
CREATE TABLE IF NOT EXISTS sop_claims (
    run_id        TEXT PRIMARY KEY,
    sop_name      TEXT NOT NULL,
    lease_expires TEXT NOT NULL,
    json          TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_sop_claims_sop ON sop_claims(sop_name);
CREATE TABLE IF NOT EXISTS sop_proposals (
    id     TEXT PRIMARY KEY,
    status TEXT NOT NULL,
    json   TEXT NOT NULL
);
";

fn sql_err(e: rusqlite::Error) -> StoreError {
    StoreError::Backend(format!("sqlite: {e}"))
}

fn status_str(s: ProposalStatus) -> &'static str {
    match s {
        ProposalStatus::Pending => "pending",
        ProposalStatus::Applied => "applied",
        ProposalStatus::Rejected => "rejected",
        ProposalStatus::Quarantined => "quarantined",
        ProposalStatus::Stale => "stale",
    }
}

fn guard_revision(
    run_id: &str,
    stored_rev: u64,
    stored_json: &str,
    incoming_rev: u64,
    incoming_json: &str,
) -> Result<(), StoreError> {
    if incoming_rev < stored_rev {
        return Err(StoreError::StaleRevision {
            run_id: run_id.to_string(),
            have: incoming_rev,
            found: stored_rev,
        });
    }
    if incoming_rev == stored_rev && stored_json != incoming_json {
        return Err(StoreError::RevisionConflict {
            run_id: run_id.to_string(),
            revision: incoming_rev,
        });
    }
    Ok(())
}

/// Begin a run write. IMMEDIATE takes the database write lock before the
/// guard reads the stored row, so another connection (a second engine over
/// the same file) cannot commit between the guard and the write.
fn write_transaction(conn: &mut Connection) -> Result<rusqlite::Transaction<'_>, StoreError> {
    conn.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_err)
}

/// A terminal row is final: an active write never reopens it, and a terminal
/// write is accepted only as a byte-identical retry.
fn guard_terminal(
    run_id: &str,
    stored_terminal: bool,
    stored_json: &str,
    incoming_json: &str,
    finishing: bool,
) -> Result<(), StoreError> {
    if stored_terminal && !(finishing && stored_json == incoming_json) {
        return Err(StoreError::TerminalRun {
            run_id: run_id.to_string(),
        });
    }
    Ok(())
}

/// Durable run store. Selected by `build_run_store` when `persist_runs = true`
/// with the default `"sqlite"` backend.
pub struct SqliteRunStore {
    conn: Arc<Mutex<Connection>>,
    nonblocking: bool,
}

impl SqliteRunStore {
    /// Open (creating if absent) a database at `path`.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let conn = Connection::open(path).map_err(sql_err)?;
        Self::init(conn)
    }

    /// In-memory database (tests + the no-durability fallback).
    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory().map_err(sql_err)?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, StoreError> {
        conn.execute_batch(SCHEMA).map_err(sql_err)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            nonblocking: false,
        })
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, StoreError> {
        let conn = if self.nonblocking {
            self.conn.try_lock().map_err(|_| {
                StoreError::Backend(crate::i18n::get_required_cli_string("sop-store-busy"))
            })?
        } else {
            self.conn
                .lock()
                .map_err(|_| StoreError::Backend("sqlite run store lock poisoned".into()))?
        };
        // Every acquisition sets its own timeout while exclusively holding the
        // connection. No ambient setting can leak from an RPC to a daemon call.
        conn.busy_timeout(std::time::Duration::from_millis(if self.nonblocking {
            0
        } else {
            5000
        }))
        .map_err(sql_err)?;
        Ok(conn)
    }
}

impl SopRunStore for SqliteRunStore {
    fn nonblocking(&self) -> Result<Arc<dyn SopRunStore>, StoreError> {
        Ok(Arc::new(Self {
            conn: Arc::clone(&self.conn),
            nonblocking: true,
        }))
    }

    fn save_run(&self, run: &PersistedRun) -> Result<(), StoreError> {
        let mut g = self.lock()?;
        let id = run.run_id();
        let json = serde_json::to_string(run)?;
        let tx = write_transaction(&mut g)?;
        let existing: Option<(i64, String, bool)> = tx
            .query_row(
                "SELECT revision, json, terminal FROM sop_runs WHERE run_id=?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0)),
            )
            .optional()
            .map_err(sql_err)?;
        if let Some((rev, existing_json, terminal)) = existing {
            guard_terminal(id, terminal, &existing_json, &json, false)?;
            guard_revision(id, rev as u64, &existing_json, run.revision, &json)?;
        }
        tx.execute(
            "INSERT INTO sop_runs (run_id, revision, terminal, last_progress_at, json)
             VALUES (?1, ?2, 0, ?3, ?4)
             ON CONFLICT(run_id) DO UPDATE SET
                 revision=excluded.revision,
                 terminal=excluded.terminal,
                 last_progress_at=excluded.last_progress_at,
                 json=excluded.json",
            params![id, run.revision as i64, run.last_progress_at, json],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(())
    }

    fn save_run_with_pending_capacity(
        &self,
        run: &PersistedRun,
        max_pending: usize,
    ) -> Result<bool, StoreError> {
        let mut g = self.lock()?;
        let id = run.run_id();
        let json = serde_json::to_string(run)?;
        let tx = write_transaction(&mut g)?;

        if max_pending > 0 {
            let pending = {
                let mut stmt = tx
                    .prepare("SELECT json FROM sop_runs WHERE terminal=0")
                    .map_err(sql_err)?;
                let mut rows = stmt.query([]).map_err(sql_err)?;
                let mut pending = 0usize;
                while let Some(row) = rows.next().map_err(sql_err)? {
                    let raw: String = row.get(0).map_err(sql_err)?;
                    let existing: PersistedRun = serde_json::from_str(&raw)?;
                    if pending_capacity_member(&existing, run) {
                        pending += 1;
                    }
                }
                pending
            };
            if pending >= max_pending {
                return Ok(false);
            }
        }

        let existing: Option<(i64, String, bool)> = tx
            .query_row(
                "SELECT revision, json, terminal FROM sop_runs WHERE run_id=?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0)),
            )
            .optional()
            .map_err(sql_err)?;
        if let Some((rev, existing_json, terminal)) = existing {
            guard_terminal(id, terminal, &existing_json, &json, false)?;
            guard_revision(id, rev as u64, &existing_json, run.revision, &json)?;
        }
        tx.execute(
            "INSERT INTO sop_runs (run_id, revision, terminal, last_progress_at, json)
             VALUES (?1, ?2, 0, ?3, ?4)
             ON CONFLICT(run_id) DO UPDATE SET
                 revision=excluded.revision,
                 terminal=excluded.terminal,
                 last_progress_at=excluded.last_progress_at,
                 json=excluded.json",
            params![id, run.revision as i64, run.last_progress_at, json],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(true)
    }

    fn save_run_with_event(
        &self,
        run: &PersistedRun,
        ev: &SopEventRecord,
    ) -> Result<u64, StoreError> {
        let mut g = self.lock()?;
        let id = run.run_id();
        let json = serde_json::to_string(run)?;
        let payload = serde_json::to_string(&ev.payload)?;
        let tx = write_transaction(&mut g)?;
        let existing: Option<(i64, String, bool)> = tx
            .query_row(
                "SELECT revision, json, terminal FROM sop_runs WHERE run_id=?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0)),
            )
            .optional()
            .map_err(sql_err)?;
        if let Some((rev, existing_json, terminal)) = existing {
            guard_terminal(id, terminal, &existing_json, &json, false)?;
            guard_revision(id, rev as u64, &existing_json, run.revision, &json)?;
        }
        tx.execute(
            "INSERT INTO sop_runs (run_id, revision, terminal, last_progress_at, json)
             VALUES (?1, ?2, 0, ?3, ?4)
             ON CONFLICT(run_id) DO UPDATE SET
                 revision=excluded.revision,
                 terminal=excluded.terminal,
                 last_progress_at=excluded.last_progress_at,
                 json=excluded.json",
            params![id, run.revision as i64, run.last_progress_at, json],
        )
        .map_err(sql_err)?;
        tx.execute(
            "INSERT INTO sop_events (run_id, ts, kind, actor, reason, payload)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![ev.run_id, ev.ts, ev.kind, ev.actor, ev.reason, payload],
        )
        .map_err(sql_err)?;
        let seq = tx.last_insert_rowid() as u64;
        tx.commit().map_err(sql_err)?;
        Ok(seq)
    }

    fn finish_run(&self, run_id: &str, terminal: &PersistedRun) -> Result<(), StoreError> {
        let mut g = self.lock()?;
        let json = serde_json::to_string(terminal)?;
        let tx = write_transaction(&mut g)?;
        let existing: Option<(i64, String, bool)> = tx
            .query_row(
                "SELECT revision, json, terminal FROM sop_runs WHERE run_id=?1",
                params![run_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0)),
            )
            .optional()
            .map_err(sql_err)?;
        if let Some((rev, existing_json, stored_terminal)) = existing {
            guard_terminal(run_id, stored_terminal, &existing_json, &json, true)?;
            guard_revision(run_id, rev as u64, &existing_json, terminal.revision, &json)?;
        }
        tx.execute(
            "INSERT INTO sop_runs (run_id, revision, terminal, last_progress_at, json)
             VALUES (?1, ?2, 1, ?3, ?4)
             ON CONFLICT(run_id) DO UPDATE SET
                 revision=excluded.revision,
                 terminal=1,
                 last_progress_at=excluded.last_progress_at,
                 json=excluded.json",
            params![
                run_id,
                terminal.revision as i64,
                terminal.last_progress_at,
                json
            ],
        )
        .map_err(sql_err)?;
        tx.execute("DELETE FROM sop_claims WHERE run_id=?1", params![run_id])
            .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(())
    }

    fn finish_run_with_event(
        &self,
        run_id: &str,
        terminal: &PersistedRun,
        ev: &SopEventRecord,
    ) -> Result<u64, StoreError> {
        let mut g = self.lock()?;
        let json = serde_json::to_string(terminal)?;
        let payload = serde_json::to_string(&ev.payload)?;
        let tx = write_transaction(&mut g)?;
        let existing: Option<(i64, String, bool)> = tx
            .query_row(
                "SELECT revision, json, terminal FROM sop_runs WHERE run_id=?1",
                params![run_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0)),
            )
            .optional()
            .map_err(sql_err)?;
        if let Some((rev, existing_json, stored_terminal)) = existing {
            guard_terminal(run_id, stored_terminal, &existing_json, &json, true)?;
            guard_revision(run_id, rev as u64, &existing_json, terminal.revision, &json)?;
        }
        tx.execute(
            "INSERT INTO sop_runs (run_id, revision, terminal, last_progress_at, json)
             VALUES (?1, ?2, 1, ?3, ?4)
             ON CONFLICT(run_id) DO UPDATE SET
                 revision=excluded.revision,
                 terminal=1,
                 last_progress_at=excluded.last_progress_at,
                 json=excluded.json",
            params![
                run_id,
                terminal.revision as i64,
                terminal.last_progress_at,
                json
            ],
        )
        .map_err(sql_err)?;
        tx.execute("DELETE FROM sop_claims WHERE run_id=?1", params![run_id])
            .map_err(sql_err)?;
        tx.execute(
            "INSERT INTO sop_events (run_id, ts, kind, actor, reason, payload)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![ev.run_id, ev.ts, ev.kind, ev.actor, ev.reason, payload],
        )
        .map_err(sql_err)?;
        let seq = tx.last_insert_rowid() as u64;
        tx.commit().map_err(sql_err)?;
        Ok(seq)
    }

    fn load_active_runs(&self) -> Result<Vec<PersistedRun>, StoreError> {
        let g = self.lock()?;
        let mut stmt = g
            .prepare("SELECT json FROM sop_runs WHERE terminal=0")
            .map_err(sql_err)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(sql_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row.map_err(sql_err)?)?);
        }
        Ok(out)
    }

    fn load_terminal_runs(&self, limit: usize) -> Result<Vec<PersistedRun>, StoreError> {
        let g = self.lock()?;
        let mut stmt = g
            .prepare("SELECT json FROM sop_runs WHERE terminal=1")
            .map_err(sql_err)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(sql_err)?;
        let mut out: Vec<PersistedRun> = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row.map_err(sql_err)?)?);
        }
        out.sort_by(|a, b| b.run.started_at.cmp(&a.run.started_at));
        if limit > 0 && out.len() > limit {
            out.truncate(limit);
        }
        Ok(out)
    }

    fn load_run(&self, run_id: &str) -> Result<Option<PersistedRun>, StoreError> {
        let g = self.lock()?;
        let json: Option<String> = g
            .query_row(
                "SELECT json FROM sop_runs WHERE run_id=?1",
                params![run_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        match json {
            Some(j) => Ok(Some(serde_json::from_str(&j)?)),
            None => Ok(None),
        }
    }

    fn last_terminal_completed_at(&self, sop_name: &str) -> Result<Option<String>, StoreError> {
        let g = self.lock()?;
        // `completed_at` lives inside the run JSON, not a column. Pull the
        // successful terminal rows for this SOP (bounded by retention) and take
        // the max completion. ISO-8601 UTC ("...Z") timestamps sort lexically
        // in completion order.
        let mut stmt = g
            .prepare("SELECT json FROM sop_runs WHERE terminal=1")
            .map_err(sql_err)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(sql_err)?;
        let mut latest: Option<String> = None;
        for row in rows {
            let pr: PersistedRun = serde_json::from_str(&row.map_err(sql_err)?)?;
            if pr.run.sop_name != sop_name
                || pr.run.status != crate::sop::types::SopRunStatus::Completed
            {
                continue;
            }
            if let Some(completed) = pr.run.completed_at
                && latest.as_deref().is_none_or(|cur| cur < completed.as_str())
            {
                latest = Some(completed);
            }
        }
        Ok(latest)
    }

    fn try_claim_run(
        &self,
        run_id: &str,
        sop_name: &str,
        per_sop_cap: usize,
        global_cap: usize,
    ) -> Result<Option<ClaimToken>, StoreError> {
        let g = self.lock()?;
        // A terminal run is not re-claimable.
        let terminal: Option<i64> = g
            .query_row(
                "SELECT terminal FROM sop_runs WHERE run_id=?1",
                params![run_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        if terminal == Some(1) {
            return Ok(None);
        }
        // Already claimed?
        let claimed: Option<i64> = g
            .query_row(
                "SELECT 1 FROM sop_claims WHERE run_id=?1",
                params![run_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        if claimed.is_some() {
            return Ok(None);
        }
        // Both caps are enforced while the connection lock is held, so the
        // read-counts + insert are atomic within the process (mirrors the engine
        // `can_start`). A cap of 0 admits nothing.
        let per_sop: i64 = g
            .query_row(
                "SELECT COUNT(*) FROM sop_claims WHERE sop_name=?1",
                params![sop_name],
                |r| r.get(0),
            )
            .map_err(sql_err)?;
        if per_sop as usize >= per_sop_cap {
            return Ok(None);
        }
        let total: i64 = g
            .query_row("SELECT COUNT(*) FROM sop_claims", [], |r| r.get(0))
            .map_err(sql_err)?;
        if total as usize >= global_cap {
            return Ok(None);
        }
        let now = Utc::now();
        let token = ClaimToken {
            run_id: run_id.to_string(),
            sop_name: sop_name.to_string(),
            claimed_at: now.to_rfc3339(),
            lease_expires: (now + Duration::seconds(DEFAULT_CLAIM_LEASE_SECS)).to_rfc3339(),
            holder: format!("pid-{}", std::process::id()),
        };
        let json = serde_json::to_string(&token)?;
        g.execute(
            "INSERT INTO sop_claims (run_id, sop_name, lease_expires, json) VALUES (?1, ?2, ?3, ?4)",
            params![token.run_id, token.sop_name, token.lease_expires, json],
        )
        .map_err(sql_err)?;
        Ok(Some(token))
    }

    fn renew_claim_for_restore(
        &self,
        run_id: &str,
        sop_name: &str,
    ) -> Result<ClaimToken, StoreError> {
        let g = self.lock()?;
        // No cap check: a restored run was already admitted before the restart.
        // Upsert so a re-run of restore is idempotent and a stale lease is refreshed.
        let now = Utc::now();
        let token = ClaimToken {
            run_id: run_id.to_string(),
            sop_name: sop_name.to_string(),
            claimed_at: now.to_rfc3339(),
            lease_expires: (now + Duration::seconds(DEFAULT_CLAIM_LEASE_SECS)).to_rfc3339(),
            holder: format!("pid-{}", std::process::id()),
        };
        let json = serde_json::to_string(&token)?;
        g.execute(
            "INSERT INTO sop_claims (run_id, sop_name, lease_expires, json) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(run_id) DO UPDATE SET
                 sop_name=excluded.sop_name,
                 lease_expires=excluded.lease_expires,
                 json=excluded.json",
            params![token.run_id, token.sop_name, token.lease_expires, json],
        )
        .map_err(sql_err)?;
        Ok(token)
    }

    fn try_claim_abandoned_pause(
        &self,
        run_id: &str,
        sop_name: &str,
        revision: u64,
    ) -> Result<bool, StoreError> {
        let g = self.lock()?;
        let now = Utc::now();
        let token = ClaimToken {
            run_id: run_id.to_owned(),
            sop_name: sop_name.to_owned(),
            claimed_at: now.to_rfc3339(),
            lease_expires: (now + Duration::seconds(DEFAULT_CLAIM_LEASE_SECS)).to_rfc3339(),
            holder: format!("pid-{}", std::process::id()),
        };
        // The heartbeat updates the indexed lease column, not the token JSON.
        // Check it and the run revision in the same write as the reservation.
        let changed = g
            .execute(
                "INSERT INTO sop_claims (run_id, sop_name, lease_expires, json)
             SELECT run_id, ?2, ?3, ?4 FROM sop_runs
             WHERE run_id=?1 AND revision=?5 AND terminal=0
             ON CONFLICT(run_id) DO UPDATE SET
                 lease_expires=excluded.lease_expires, json=excluded.json
             WHERE sop_claims.lease_expires <= ?6",
                params![
                    run_id,
                    sop_name,
                    token.lease_expires,
                    serde_json::to_string(&token)?,
                    revision,
                    token.claimed_at
                ],
            )
            .map_err(sql_err)?;
        Ok(changed == 1)
    }

    fn mark_claim_retained_after_terminal_rollback(&self, run_id: &str) -> Result<(), StoreError> {
        let g = self.lock()?;
        let raw: Option<String> = g
            .query_row(
                "SELECT json FROM sop_claims WHERE run_id=?1",
                params![run_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        let Some(raw) = raw else {
            return Ok(());
        };
        let mut token: ClaimToken = serde_json::from_str(&raw)?;
        token.holder = RETAINED_TERMINAL_ROLLBACK_HOLDER.to_string();
        g.execute(
            "UPDATE sop_claims SET json=?1 WHERE run_id=?2",
            params![serde_json::to_string(&token)?, run_id],
        )
        .map_err(sql_err)?;
        Ok(())
    }

    fn has_retained_terminal_rollback_claim(&self, run_id: &str) -> Result<bool, StoreError> {
        let g = self.lock()?;
        let raw: Option<String> = g
            .query_row(
                "SELECT json FROM sop_claims WHERE run_id=?1",
                params![run_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        let Some(raw) = raw else {
            return Ok(false);
        };
        let token: ClaimToken = serde_json::from_str(&raw)?;
        Ok(token.holder == RETAINED_TERMINAL_ROLLBACK_HOLDER)
    }

    fn claim_counts(&self, sop_name: &str) -> Result<(usize, usize), StoreError> {
        let g = self.lock()?;
        let per_sop: i64 = g
            .query_row(
                "SELECT COUNT(*) FROM sop_claims WHERE sop_name=?1",
                params![sop_name],
                |r| r.get(0),
            )
            .map_err(sql_err)?;
        let total: i64 = g
            .query_row("SELECT COUNT(*) FROM sop_claims", [], |r| r.get(0))
            .map_err(sql_err)?;
        Ok((per_sop as usize, total as usize))
    }

    fn heartbeat_claim(&self, token: &ClaimToken) -> Result<(), StoreError> {
        let g = self.lock()?;
        let lease = (Utc::now() + Duration::seconds(DEFAULT_CLAIM_LEASE_SECS)).to_rfc3339();
        g.execute(
            "UPDATE sop_claims SET lease_expires=?1 WHERE run_id=?2",
            params![lease, token.run_id],
        )
        .map_err(sql_err)?;
        Ok(())
    }

    fn release_claim(&self, token: &ClaimToken) -> Result<(), StoreError> {
        self.lock()?
            .execute(
                "DELETE FROM sop_claims WHERE run_id=?1",
                params![token.run_id],
            )
            .map_err(sql_err)?;
        Ok(())
    }

    fn expired_claims(&self, now_iso: &str) -> Result<Vec<ClaimToken>, StoreError> {
        let g = self.lock()?;
        let mut stmt = g
            .prepare("SELECT json FROM sop_claims WHERE lease_expires <= ?1")
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![now_iso], |r| r.get::<_, String>(0))
            .map_err(sql_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row.map_err(sql_err)?)?);
        }
        Ok(out)
    }

    fn append_event(&self, ev: &SopEventRecord) -> Result<u64, StoreError> {
        let g = self.lock()?;
        let payload = serde_json::to_string(&ev.payload)?;
        g.execute(
            "INSERT INTO sop_events (run_id, ts, kind, actor, reason, payload)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![ev.run_id, ev.ts, ev.kind, ev.actor, ev.reason, payload],
        )
        .map_err(sql_err)?;
        Ok(g.last_insert_rowid() as u64)
    }

    fn list_events(&self, run_id: &str) -> Result<Vec<SopEventRecord>, StoreError> {
        let g = self.lock()?;
        let mut stmt = g
            .prepare(
                "SELECT seq, ts, kind, actor, reason, payload FROM sop_events
                 WHERE run_id=?1 ORDER BY seq",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![run_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })
            .map_err(sql_err)?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, ts, kind, actor, reason, payload_s) = row.map_err(sql_err)?;
            out.push(SopEventRecord {
                run_id: run_id.to_string(),
                seq: seq as u64,
                ts,
                kind,
                actor,
                reason,
                payload: serde_json::from_str(&payload_s)?,
            });
        }
        Ok(out)
    }

    fn save_proposal(&self, p: &ProposalRecord) -> Result<(), StoreError> {
        let g = self.lock()?;
        let json = serde_json::to_string(p)?;
        g.execute(
            "INSERT INTO sop_proposals (id, status, json) VALUES (?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET status=excluded.status, json=excluded.json",
            params![p.id, status_str(p.status), json],
        )
        .map_err(sql_err)?;
        Ok(())
    }

    fn load_proposal(&self, id: &str) -> Result<Option<ProposalRecord>, StoreError> {
        let g = self.lock()?;
        let json: Option<String> = g
            .query_row(
                "SELECT json FROM sop_proposals WHERE id=?1",
                params![id],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        match json {
            Some(j) => Ok(Some(serde_json::from_str(&j)?)),
            None => Ok(None),
        }
    }

    fn list_proposals(
        &self,
        status: Option<ProposalStatus>,
    ) -> Result<Vec<ProposalRecord>, StoreError> {
        let g = self.lock()?;
        let (sql, bind): (&str, Option<&'static str>) = match status {
            Some(s) => (
                "SELECT json FROM sop_proposals WHERE status=?1",
                Some(status_str(s)),
            ),
            None => ("SELECT json FROM sop_proposals", None),
        };
        let mut stmt = g.prepare(sql).map_err(sql_err)?;
        let mut out = Vec::new();
        if let Some(s) = bind {
            let rows = stmt
                .query_map(params![s], |r| r.get::<_, String>(0))
                .map_err(sql_err)?;
            for row in rows {
                out.push(serde_json::from_str(&row.map_err(sql_err)?)?);
            }
        } else {
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(sql_err)?;
            for row in rows {
                out.push(serde_json::from_str(&row.map_err(sql_err)?)?);
            }
        }
        Ok(out)
    }

    fn prune(&self, policy: &RetentionPolicy) -> Result<usize, StoreError> {
        let g = self.lock()?;
        let mut dropped = 0usize;
        if policy.max_terminal > 0 {
            let total: i64 = g
                .query_row("SELECT COUNT(*) FROM sop_runs WHERE terminal=1", [], |r| {
                    r.get(0)
                })
                .map_err(sql_err)?;
            if total as usize > policy.max_terminal {
                let drop_n = (total as usize - policy.max_terminal) as i64;
                // Oldest terminal runs first (by last_progress_at). Events before runs.
                g.execute(
                    "DELETE FROM sop_events WHERE run_id IN
                       (SELECT run_id FROM sop_runs WHERE terminal=1
                        ORDER BY last_progress_at ASC LIMIT ?1)",
                    params![drop_n],
                )
                .map_err(sql_err)?;
                dropped += g
                    .execute(
                        "DELETE FROM sop_runs WHERE run_id IN
                           (SELECT run_id FROM sop_runs WHERE terminal=1
                            ORDER BY last_progress_at ASC LIMIT ?1)",
                        params![drop_n],
                    )
                    .map_err(sql_err)?;
            }
        }
        if let Some(keep) = policy.keep_secs {
            let cutoff = (Utc::now() - Duration::seconds(keep as i64)).to_rfc3339();
            g.execute(
                "DELETE FROM sop_events WHERE run_id IN
                   (SELECT run_id FROM sop_runs WHERE terminal=1 AND last_progress_at < ?1)",
                params![cutoff],
            )
            .map_err(sql_err)?;
            dropped += g
                .execute(
                    "DELETE FROM sop_runs WHERE terminal=1 AND last_progress_at < ?1",
                    params![cutoff],
                )
                .map_err(sql_err)?;
        }
        Ok(dropped)
    }

    fn health_check(&self) -> bool {
        match self.lock() {
            Ok(g) => g.query_row("SELECT 1", [], |r| r.get::<_, i64>(0)).is_ok(),
            Err(_) => false,
        }
    }

    fn backend(&self) -> &'static str {
        "sqlite"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sop::types::{SopEvent, SopRun, SopRunStatus, SopTriggerSource};
    use serde_json::json;

    fn run(id: &str, status: SopRunStatus, last_progress: &str) -> PersistedRun {
        let r = SopRun {
            run_id: id.to_string(),
            sop_name: "deploy".to_string(),
            initiating_agent: None,
            memory_owner: None,
            trigger_event: SopEvent {
                source: SopTriggerSource::Manual,
                topic: None,
                payload: None,
                timestamp: "t".to_string(),
            },
            frame_marker_id: format!("marker-{id}"),
            status,
            current_step: 0,
            total_steps: 1,
            started_at: last_progress.to_string(),
            completed_at: None,
            failure_reason: None,
            step_results: vec![],
            waiting_since: None,
            llm_calls_saved: 0,
            revision: 0,
            revision_base: 0,
            decided_mode: None,
            decisions: std::collections::BTreeMap::new(),
        };
        PersistedRun::new(r, last_progress.to_string(), SopTriggerSource::Manual)
    }

    fn ev(run_id: &str, kind: &str) -> SopEventRecord {
        SopEventRecord {
            run_id: run_id.to_string(),
            seq: 0,
            ts: "t".to_string(),
            kind: kind.to_string(),
            actor: None,
            reason: None,
            payload: json!({}),
        }
    }

    #[test]
    fn runs_save_load_finish_roundtrip() {
        let s = SqliteRunStore::open_in_memory().unwrap();
        s.save_run(&run("r1", SopRunStatus::Running, "1")).unwrap();
        assert_eq!(s.load_active_runs().unwrap().len(), 1);
        assert!(s.load_run("r1").unwrap().is_some());
        // Finishing is a state transition, so it carries a bumped revision.
        let mut terminal = run("r1", SopRunStatus::Completed, "2");
        terminal.revision = 1;
        s.finish_run("r1", &terminal).unwrap();
        assert_eq!(
            s.load_active_runs().unwrap().len(),
            0,
            "terminal excluded from active"
        );
        assert!(
            s.load_run("r1").unwrap().is_some(),
            "terminal still loadable"
        );
        assert_eq!(s.backend(), "sqlite");
        assert!(s.health_check());
    }

    #[test]
    fn terminal_run_is_final() {
        let s = SqliteRunStore::open_in_memory().unwrap();
        s.save_run(&run("r1", SopRunStatus::Running, "1")).unwrap();
        let mut terminal = run("r1", SopRunStatus::Completed, "2");
        terminal.revision = 1;
        s.finish_run("r1", &terminal).unwrap();

        // An active write at a newer revision must not reopen the run.
        let mut reopened = run("r1", SopRunStatus::Running, "3");
        reopened.revision = 2;
        let err = s.save_run(&reopened).unwrap_err();
        assert!(err.to_string().contains("terminal"), "got {err}");
        assert!(
            s.save_run_with_event(&reopened, &ev("r1", "step_promoted"))
                .is_err()
        );
        assert!(s.save_run_with_pending_capacity(&reopened, 0).is_err());
        // A second, different terminal write must not replace the first.
        let mut refinished = run("r1", SopRunStatus::Failed, "3");
        refinished.revision = 2;
        assert!(s.finish_run("r1", &refinished).is_err());
        assert!(
            s.finish_run_with_event("r1", &refinished, &ev("r1", "run_failed"))
                .is_err()
        );
        // A byte-identical retry of the terminal write stays idempotent.
        s.finish_run("r1", &terminal).unwrap();

        let stored = s.load_run("r1").unwrap().unwrap();
        assert_eq!(stored.revision, 1);
        assert_eq!(stored.run.status, SopRunStatus::Completed);
        assert!(
            s.load_active_runs().unwrap().is_empty(),
            "the run must not come back on the next restore"
        );
        assert!(
            s.list_events("r1").unwrap().is_empty(),
            "a refused write appends no event"
        );
    }

    /// Each engine opens its own connection to the run database, so the
    /// terminal guard has to hold across connections, not just within one.
    #[test]
    fn terminal_run_is_final_across_connections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runs.db");
        let a = SqliteRunStore::open(&path).unwrap();
        let b = SqliteRunStore::open(&path).unwrap();
        a.save_run(&run("r1", SopRunStatus::Running, "1")).unwrap();
        let mut terminal = run("r1", SopRunStatus::Completed, "2");
        terminal.revision = 1;
        a.finish_run("r1", &terminal).unwrap();

        let mut reopened = run("r1", SopRunStatus::Running, "3");
        reopened.revision = 2;
        let err = b.save_run(&reopened).unwrap_err();
        assert!(err.to_string().contains("terminal"), "got {err}");
        assert!(b.load_active_runs().unwrap().is_empty());
        assert_eq!(
            a.load_run("r1").unwrap().unwrap().run.status,
            SopRunStatus::Completed
        );
    }

    #[test]
    fn sqlite_schema_refuses_only_the_terminal_to_active_transition() {
        let store = SqliteRunStore::open_in_memory().unwrap();
        let conn = store.lock().unwrap();
        conn.execute_batch(
            "INSERT INTO sop_runs(run_id, revision, json) VALUES ('run', 0, '{}');
             UPDATE sop_runs SET terminal=0, revision=1;
             UPDATE sop_runs SET terminal=1, revision=2;
             UPDATE sop_runs SET terminal=1;",
        )
        .unwrap();

        let err = conn
            .execute("UPDATE sop_runs SET terminal=0, revision=3", [])
            .unwrap_err();
        assert_eq!(
            err.sqlite_extended_error_code(),
            Some(rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER)
        );
        let row: (i64, i64) = conn
            .query_row("SELECT terminal, revision FROM sop_runs", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(row, (1, 2));
    }

    #[test]
    fn opening_existing_sqlite_store_protects_terminal_history_from_older_writers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runs.db");
        let old_writer = Connection::open(&path).unwrap();
        // A database with the sop_runs schema from before the terminal trigger.
        old_writer
            .execute_batch(
                "CREATE TABLE sop_runs (
                    run_id TEXT PRIMARY KEY, revision INTEGER NOT NULL,
                    terminal INTEGER NOT NULL DEFAULT 0, last_progress_at TEXT, json TEXT NOT NULL
                 );
                 INSERT INTO sop_runs VALUES ('run', 7, 1, 'before', '{}');",
            )
            .unwrap();

        drop(SqliteRunStore::open(&path).unwrap());
        drop(SqliteRunStore::open(&path).unwrap());
        // The older save_run writer uses ON CONFLICT DO UPDATE on its own connection.
        let err = old_writer
            .execute(
                "INSERT INTO sop_runs VALUES ('run', 8, 0, 'after', 'new')
                 ON CONFLICT(run_id) DO UPDATE SET terminal=excluded.terminal,
                     revision=excluded.revision, last_progress_at=excluded.last_progress_at,
                     json=excluded.json",
                [],
            )
            .unwrap_err();
        assert_eq!(
            err.sqlite_extended_error_code(),
            Some(rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER)
        );
        let preserved: bool = old_writer
            .query_row(
                "SELECT revision=7 AND terminal=1 AND last_progress_at='before' AND json='{}'
                 FROM sop_runs WHERE run_id='run'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(preserved);
    }

    #[test]
    fn cancelled_run_is_skipped_on_rehydration_and_releases_claim() {
        let s = SqliteRunStore::open_in_memory().unwrap();
        let mut r1 = run("r1", SopRunStatus::Running, "1");
        r1.revision = 1;
        s.save_run(&r1).unwrap();
        s.try_claim_run("r1", "deploy", 1, 1).unwrap().unwrap();
        assert_eq!(s.load_active_runs().unwrap().len(), 1);

        // A terminal run is never re-claimable (`claim_single_winner_cap_and_terminal`),
        // so the release is proven through the per-sop cap instead: a second run
        // cannot claim while r1 holds the sole slot.
        s.save_run(&run("r2", SopRunStatus::Running, "1")).unwrap();
        assert!(
            s.try_claim_run("r2", "deploy", 1, 1).unwrap().is_none(),
            "the cap of 1 is exhausted while r1 holds its claim"
        );

        // Cancellation persists terminal state and its audit event atomically,
        // the same store call an operator cancel endpoint uses.
        let mut cancelled = run("r1", SopRunStatus::Cancelled, "2");
        cancelled.revision = 2;
        s.finish_run_with_event("r1", &cancelled, &ev("r1", "run_cancelled"))
            .unwrap();

        let active_ids: Vec<String> = s
            .load_active_runs()
            .unwrap()
            .into_iter()
            .map(|p| p.run.run_id)
            .collect();
        assert_eq!(
            active_ids,
            vec!["r2".to_string()],
            "a cancelled run must be skipped on restart rehydration; r2 stays active"
        );
        assert!(
            s.try_claim_run("r2", "deploy", 1, 1).unwrap().is_some(),
            "cancellation must release r1's claim, freeing the per-sop cap slot for r2"
        );
        assert!(
            s.list_events("r1")
                .unwrap()
                .iter()
                .any(|e| e.kind == "run_cancelled"),
            "the cancellation audit event must be durable"
        );
    }

    #[test]
    fn failed_run_reason_survives_file_backed_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("runs.db");

        {
            let store = SqliteRunStore::open(&db).unwrap();
            store
                .save_run(&run("failed", SopRunStatus::Running, "1"))
                .unwrap();

            let mut terminal = run("failed", SopRunStatus::Failed, "2");
            terminal.revision = 1;
            terminal.run.failure_reason = Some("disk quota exceeded".to_string());
            store.finish_run("failed", &terminal).unwrap();
        }

        let reopened = SqliteRunStore::open(&db).unwrap();
        let persisted = reopened
            .load_run("failed")
            .unwrap()
            .expect("failed terminal run remains readable after reopening SQLite");
        assert_eq!(persisted.run.status, SopRunStatus::Failed);
        assert_eq!(
            persisted.run.failure_reason.as_deref(),
            Some("disk quota exceeded")
        );
    }

    #[test]
    fn load_terminal_runs_filters_orders_and_limits() {
        let s = SqliteRunStore::open_in_memory().unwrap();
        // One active run must never surface in the terminal load.
        s.save_run(&run("active", SopRunStatus::Running, "1"))
            .unwrap();
        // Three terminal runs finished at ascending progress marks.
        for (id, prog) in [("t-old", "1"), ("t-mid", "2"), ("t-new", "3")] {
            s.save_run(&run(id, SopRunStatus::Running, prog)).unwrap();
            let mut terminal = run(id, SopRunStatus::Completed, prog);
            terminal.revision = 1;
            s.finish_run(id, &terminal).unwrap();
        }

        let all = s.load_terminal_runs(0).unwrap();
        assert_eq!(all.len(), 3, "unbounded load returns every terminal run");
        assert!(
            all.iter().all(|r| r.run.run_id != "active"),
            "active run excluded from terminal load"
        );
        let ids: Vec<&str> = all.iter().map(|r| r.run.run_id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["t-new", "t-mid", "t-old"],
            "terminal runs ordered newest-first by started_at"
        );

        let capped = s.load_terminal_runs(2).unwrap();
        assert_eq!(capped.len(), 2, "limit truncates the tail");
        assert_eq!(
            capped
                .iter()
                .map(|r| r.run.run_id.as_str())
                .collect::<Vec<_>>(),
            vec!["t-new", "t-mid"],
            "limit keeps the newest runs"
        );
    }

    #[test]
    fn save_run_rejects_stale_revision() {
        let s = SqliteRunStore::open_in_memory().unwrap();
        let mut newer = run("r1", SopRunStatus::Running, "1");
        newer.revision = 5;
        s.save_run(&newer).unwrap();
        let older = run("r1", SopRunStatus::Running, "1"); // revision 0
        assert!(matches!(
            s.save_run(&older),
            Err(StoreError::StaleRevision { .. })
        ));
    }

    #[test]
    fn claim_single_winner_cap_and_terminal() {
        let s = SqliteRunStore::open_in_memory().unwrap();
        assert!(s.try_claim_run("r1", "deploy", 2, 2).unwrap().is_some());
        assert!(
            s.try_claim_run("r1", "deploy", 2, 2).unwrap().is_none(),
            "dup refused"
        );
        assert!(s.try_claim_run("r2", "deploy", 2, 2).unwrap().is_some());
        assert!(
            s.try_claim_run("r3", "deploy", 2, 2).unwrap().is_none(),
            "cap reached"
        );
        // terminal run not re-claimable
        s.finish_run("rT", &run("rT", SopRunStatus::Completed, "1"))
            .unwrap();
        assert!(
            s.try_claim_run("rT", "deploy", 0, 0).unwrap().is_none(),
            "terminal not claimable"
        );
    }

    #[test]
    fn save_run_rejects_divergent_same_revision() {
        let s = SqliteRunStore::open_in_memory().unwrap();
        let mut base = run("r1", SopRunStatus::Running, "1");
        base.revision = 5;
        s.save_run(&base).unwrap();
        // A byte-identical same-revision write is an idempotent retry.
        s.save_run(&base).unwrap();
        // A divergent same-revision write is refused.
        let mut divergent = run("r1", SopRunStatus::Running, "2");
        divergent.revision = 5;
        assert!(matches!(
            s.save_run(&divergent),
            Err(StoreError::RevisionConflict { revision: 5, .. })
        ));
        // The stored run is unchanged (still revision 5, last_progress "1").
        let stored = s.load_run("r1").unwrap().unwrap();
        assert_eq!(stored.revision, 5);
        assert_eq!(stored.last_progress_at, "1");
    }

    /// Two writers that build the same state from the same revision write
    /// records that differ only in their writer. The second is a competing
    /// write, not a retry of the first, so it is refused; a retry from the
    /// writer whose record is stored still matches.
    #[test]
    fn same_revision_write_from_another_writer_conflicts() {
        let s = SqliteRunStore::open_in_memory().unwrap();
        let mut first = run("r1", SopRunStatus::Running, "1");
        first.revision = 5;
        first.writer = Some("engine-a".into());
        let mut second = first.clone();
        second.writer = Some("engine-b".into());
        s.save_run(&first).unwrap();
        assert!(matches!(
            s.save_run(&second),
            Err(StoreError::RevisionConflict { revision: 5, .. })
        ));
        s.save_run(&first).unwrap();

        let mut terminal = run("r1", SopRunStatus::Completed, "2");
        terminal.revision = 6;
        terminal.writer = Some("engine-a".into());
        let mut competing = terminal.clone();
        competing.writer = Some("engine-b".into());
        s.finish_run("r1", &terminal).unwrap();
        assert!(matches!(
            s.finish_run("r1", &competing),
            Err(StoreError::TerminalRun { .. })
        ));
        s.finish_run("r1", &terminal).unwrap();
        assert_eq!(
            s.load_run("r1").unwrap().unwrap().writer.as_deref(),
            Some("engine-a")
        );
    }

    #[test]
    fn finish_run_revision_guard_protects_state_and_claim() {
        let s = SqliteRunStore::open_in_memory().unwrap();
        let mut base = run("r1", SopRunStatus::Running, "1");
        base.revision = 5;
        s.save_run(&base).unwrap();
        s.try_claim_run("r1", "deploy", 4, 4).unwrap().unwrap();

        // A stale terminal write (older revision) is refused.
        let mut stale = run("r1", SopRunStatus::Completed, "2");
        stale.revision = 4;
        assert!(matches!(
            s.finish_run("r1", &stale),
            Err(StoreError::StaleRevision { .. })
        ));
        // A divergent same-revision terminal write is refused too.
        let mut divergent = run("r1", SopRunStatus::Completed, "2");
        divergent.revision = 5;
        assert!(matches!(
            s.finish_run("r1", &divergent),
            Err(StoreError::RevisionConflict { .. })
        ));
        // State survived: still active at revision 5, claim still held.
        assert_eq!(s.load_active_runs().unwrap().len(), 1);
        assert_eq!(s.load_run("r1").unwrap().unwrap().revision, 5);
        assert!(
            s.try_claim_run("r1", "deploy", 4, 4).unwrap().is_none(),
            "claim slot still held"
        );

        // A proper terminal write at a newer revision succeeds and releases.
        let mut done = run("r1", SopRunStatus::Completed, "2");
        done.revision = 6;
        s.finish_run("r1", &done).unwrap();
        assert_eq!(s.load_active_runs().unwrap().len(), 0);
        assert_eq!(s.load_run("r1").unwrap().unwrap().revision, 6);
    }

    #[test]
    fn claim_caps_isolate_per_sop_yet_share_global() {
        let s = SqliteRunStore::open_in_memory().unwrap();
        // per_sop_cap = 1, global_cap = 3.
        assert!(s.try_claim_run("a1", "a", 1, 3).unwrap().is_some());
        // A second "a" run is blocked by the per-SOP cap...
        assert!(s.try_claim_run("a2", "a", 1, 3).unwrap().is_none());
        // ...but a different SOP is not blocked by "a" being at its cap.
        assert!(s.try_claim_run("b1", "b", 1, 3).unwrap().is_some());
        assert!(s.try_claim_run("c1", "c", 1, 3).unwrap().is_some());
        // Global cap = 3 is reached across all SOPs; a fourth distinct SOP
        // is refused even though its own per-SOP slot is free.
        assert!(s.try_claim_run("d1", "d", 1, 3).unwrap().is_none());
    }

    #[test]
    fn events_append_only_monotonic_and_ordered() {
        let s = SqliteRunStore::open_in_memory().unwrap();
        assert_eq!(s.append_event(&ev("r1", "run_started")).unwrap(), 1);
        assert_eq!(s.append_event(&ev("r1", "step_completed")).unwrap(), 2);
        assert_eq!(s.append_event(&ev("r2", "run_started")).unwrap(), 3);
        let r1 = s.list_events("r1").unwrap();
        assert_eq!(r1.len(), 2);
        assert_eq!(r1[0].seq, 1);
        assert_eq!(r1[1].kind, "step_completed");
        assert_eq!(s.list_events("r2").unwrap().len(), 1);
    }

    #[test]
    fn prune_evicts_oldest_terminal_first() {
        let s = SqliteRunStore::open_in_memory().unwrap();
        for (id, ts) in [("a", "1"), ("b", "2"), ("c", "3")] {
            s.finish_run(id, &run(id, SopRunStatus::Completed, ts))
                .unwrap();
        }
        let dropped = s
            .prune(&RetentionPolicy {
                max_terminal: 1,
                keep_secs: None,
            })
            .unwrap();
        assert_eq!(dropped, 2);
        assert!(s.load_run("c").unwrap().is_some(), "newest kept");
        assert!(s.load_run("a").unwrap().is_none(), "oldest dropped");
        assert!(s.load_run("b").unwrap().is_none());
    }

    #[test]
    fn runs_survive_reopen() {
        // Durability: a run written by one instance is visible to a fresh
        // instance opening the same file (the restart-resume guarantee).
        let path = std::env::temp_dir().join(format!("zc-sop-durable-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let a = SqliteRunStore::open(&path).unwrap();
            a.save_run(&run("r1", SopRunStatus::WaitingApproval, "1"))
                .unwrap();
        } // drop `a` - simulates daemon shutdown
        let b = SqliteRunStore::open(&path).unwrap();
        let active = b.load_active_runs().unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].run.run_id, "r1");
        assert_eq!(active[0].run.status, SopRunStatus::WaitingApproval);
        let _ = std::fs::remove_file(&path);
    }
}
