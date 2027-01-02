//! SQLite-backed session persistence with FTS5 search.

use crate::session_backend::{
    SESSION_SEARCH_MAX_LIMIT, SESSION_SEARCH_MIN_LIMIT, SessionBackend, SessionContext,
    SessionDeletionAdmission, SessionDeletionAuthorization, SessionDeletionCandidate,
    SessionMessageHit, SessionMessageQuery, SessionMetadata, SessionPromptBudget,
    SessionPromptOwner, SessionQuery, SessionState, StaleSettlement,
};
use crate::session_prompts::{
    MAX_SESSION_PROMPTS, MAX_SESSION_PROMPTS_BYTES, SessionPrompt, SessionPromptSetOutcome,
    render_session_prompts, validate_prompt, validate_prompt_id,
};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use rusqlite::types::Value;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, TransactionBehavior, params, params_from_iter,
};
use sha2::{Digest, Sha256};
use std::io::{self, BufRead, Read};
use std::path::{Path, PathBuf};
use zeroclaw_api::model_provider::ChatMessage;

/// How long opening the session store waits on another connection that holds
/// the database.
const OPEN_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Test-only rendezvous used to hold a claim between its history probe and its
/// owner write, while its write transaction is open. Production builds compile
/// this module out and the call site is `#[cfg(test)]`.
#[cfg(test)]
mod claim_gate {
    use std::collections::HashMap;
    use std::sync::{Arc, Condvar, Mutex, OnceLock};

    pub(super) struct Gate {
        reached: Mutex<bool>,
        resume: Condvar,
    }

    fn gates() -> &'static Mutex<HashMap<String, Arc<Gate>>> {
        static GATES: OnceLock<Mutex<HashMap<String, Arc<Gate>>>> = OnceLock::new();
        GATES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub(super) fn install(key: &str) -> Arc<Gate> {
        let gate = Arc::new(Gate {
            reached: Mutex::new(false),
            resume: Condvar::new(),
        });
        gates()
            .lock()
            .expect("claim gate registry poisoned")
            .insert(key.to_string(), Arc::clone(&gate));
        gate
    }

    pub(super) fn remove(key: &str) {
        gates()
            .lock()
            .expect("claim gate registry poisoned")
            .remove(key);
    }

    pub(super) fn wait_reached(gate: &Gate) {
        let mut reached = gate.reached.lock().expect("claim gate poisoned");
        while !*reached {
            reached = gate.resume.wait(reached).expect("claim gate poisoned");
        }
    }

    pub(super) fn release(gate: &Gate) {
        let mut reached = gate.reached.lock().expect("claim gate poisoned");
        *reached = false;
        gate.resume.notify_all();
    }

    /// Block the claiming thread until the test releases the gate.
    pub(super) fn pause(key: &str) {
        let gate = gates()
            .lock()
            .expect("claim gate registry poisoned")
            .get(key)
            .cloned();
        let Some(gate) = gate else {
            return;
        };
        let mut reached = gate.reached.lock().expect("claim gate poisoned");
        *reached = true;
        gate.resume.notify_all();
        while *reached {
            reached = gate.resume.wait(reached).expect("claim gate poisoned");
        }
    }
}

/// SQLite-backed session store with FTS5 and WAL mode.
pub struct SqliteSessionBackend {
    conn: Mutex<Connection>,
}

type DeletionRow = (String, Option<String>, String);

struct SqliteExistingAppend {
    backend: std::sync::Arc<SqliteSessionBackend>,
    key: String,
    incarnation: String,
}

impl crate::session_backend::ExistingSessionAppend for SqliteExistingAppend {
    fn key(&self) -> &str {
        &self.key
    }

    fn append(
        &self,
        message: &ChatMessage,
        authorize: &crate::session_backend::SessionEffectAuthorization<'_>,
        include_count: bool,
        committed: &mut dyn FnMut(),
    ) -> std::io::Result<Option<usize>> {
        let mut conn = self.backend.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(std::io::Error::other)?;
        let row = deletion_rows(&tx, std::slice::from_ref(&self.key))?.pop();
        let Some((_, owner, incarnation)) = row else {
            return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        };
        let _authority = authorize(owner.as_deref())?;
        if incarnation != self.incarnation {
            return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        }
        SqliteSessionBackend::append_on(&tx, &self.key, message, &Utc::now().to_rfc3339())
            .map_err(std::io::Error::other)?;
        let count = include_count
            .then(|| {
                tx.query_row(
                    "SELECT COUNT(*) FROM sessions WHERE session_key = ?1",
                    params![self.key],
                    |row| row.get(0),
                )
                .map_err(std::io::Error::other)
            })
            .transpose()?;
        tx.commit().map_err(std::io::Error::other)?;
        committed();
        Ok(count)
    }
}

struct SqliteDeletionAdmission {
    backend: std::sync::Arc<SqliteSessionBackend>,
    candidates: Vec<String>,
    selected: Option<DeletionRow>,
}

fn deletion_rows(conn: &Connection, candidates: &[String]) -> std::io::Result<Vec<DeletionRow>> {
    let mut rows = Vec::new();
    for key in candidates {
        let row: Option<(Option<String>, String)> = conn.query_row(
            "SELECT principal_id, prompt_incarnation FROM session_metadata WHERE session_key = ?1",
            params![key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional().map_err(std::io::Error::other)?;
        if let Some((principal, incarnation)) = row {
            rows.push((key.clone(), principal, incarnation));
        }
    }
    Ok(rows)
}

fn deletion_candidates(rows: &[DeletionRow]) -> Vec<SessionDeletionCandidate> {
    rows.iter()
        .map(|(key, principal, _)| SessionDeletionCandidate {
            key: key.clone(),
            principal: principal.clone(),
        })
        .collect()
}

fn unique_deletion_row(rows: Vec<DeletionRow>) -> std::io::Result<Option<DeletionRow>> {
    if rows.len() > 1 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "ambiguous session keys; refusing deletion",
        ));
    }
    Ok(rows.into_iter().next())
}

impl SqliteDeletionAdmission {
    fn observe_and_effect(
        &self,
        conn: &mut Connection,
        authorize: &SessionDeletionAuthorization<'_>,
        effect: &mut dyn FnMut() -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_reservation_error)?;
        let rows = deletion_rows(&tx, &self.candidates)?;
        let _authority = authorize(&deletion_candidates(&rows))?;
        if unique_deletion_row(rows)? != self.selected {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "session deletion target changed",
            ));
        }
        effect()?;
        // The transaction is a read-only reservation; no fallible commit may
        // follow an irreversible in-memory effect.
        drop(tx);
        Ok(())
    }

    fn delete_locked(
        &self,
        conn: &mut Connection,
        authorize: &SessionDeletionAuthorization<'_>,
    ) -> std::io::Result<bool> {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_reservation_error)?;
        let rows = deletion_rows(&tx, &self.candidates)?;
        let _authority = authorize(&deletion_candidates(&rows))?;
        if unique_deletion_row(rows)? != self.selected {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "session deletion target changed",
            ));
        }
        let Some((key, _, _)) = self.selected.as_ref() else {
            return Ok(false);
        };
        tx.execute("DELETE FROM sessions WHERE session_key = ?1", params![key])
            .map_err(std::io::Error::other)?;
        tx.execute(
            "DELETE FROM session_metadata WHERE session_key = ?1",
            params![key],
        )
        .map_err(std::io::Error::other)?;
        SqliteSessionBackend::delete_session_inbox_on(&tx, key).map_err(std::io::Error::other)?;
        tx.commit().map_err(std::io::Error::other)?;
        Ok(true)
    }

    fn try_locked<T>(
        &self,
        effect: impl FnOnce(&mut Connection) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        let Some(mut conn) = self.backend.conn.try_lock() else {
            return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock));
        };
        conn.busy_timeout(std::time::Duration::ZERO)
            .map_err(std::io::Error::other)?;
        let result = effect(&mut conn);
        // Restoring the configured timeout changes only future wait policy;
        // never turn an already-completed effect into a reported failure.
        if let Err(error) = conn.busy_timeout(OPEN_BUSY_TIMEOUT) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                &format!(
                    "Failed to restore SQLite busy timeout after deletion reservation: {error}"
                )
            );
        }
        result
    }
}

fn sqlite_reservation_error(error: rusqlite::Error) -> std::io::Error {
    if matches!(
        error,
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked,
                ..
            },
            _
        )
    ) {
        std::io::Error::new(std::io::ErrorKind::WouldBlock, error)
    } else {
        std::io::Error::other(error)
    }
}

impl SessionDeletionAdmission for SqliteDeletionAdmission {
    fn selected_key(&self) -> Option<&str> {
        self.selected.as_ref().map(|row| row.0.as_str())
    }

    fn principal(&self) -> Option<&str> {
        self.selected.as_ref().and_then(|row| row.1.as_deref())
    }

    fn queue_identity_is_exact(&self) -> bool {
        true
    }

    fn with_current(
        &self,
        authorize: &SessionDeletionAuthorization<'_>,
        effect: &mut dyn FnMut() -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        self.observe_and_effect(&mut self.backend.conn.lock(), authorize, effect)
    }

    fn try_with_current(
        &self,
        authorize: &SessionDeletionAuthorization<'_>,
        effect: &mut dyn FnMut() -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        self.try_locked(|conn| self.observe_and_effect(conn, authorize, effect))
    }

    fn delete(&self, authorize: &SessionDeletionAuthorization<'_>) -> std::io::Result<bool> {
        self.delete_locked(&mut self.backend.conn.lock(), authorize)
    }

    fn try_delete(&self, authorize: &SessionDeletionAuthorization<'_>) -> std::io::Result<bool> {
        self.try_locked(|conn| self.delete_locked(conn, authorize))
    }
}

fn committed_jsonl_import_receipts_exist(conn: &Connection) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM jsonl_import_receipts LIMIT 1)",
        [],
        |row| row.get(0),
    )
    .context("Failed to inspect committed JSONL import receipts")
}

pub(crate) fn has_committed_jsonl_import_receipts(workspace_dir: &Path) -> Result<bool> {
    let db_path = workspace_dir.join("sessions/sessions.db");
    match std::fs::metadata(&db_path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Failed to inspect session DB: {}", db_path.display()));
        }
    }

    let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("Failed to open session DB: {}", db_path.display()))?;
    let receipt_table_exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master \
             WHERE type = 'table' AND name = 'jsonl_import_receipts')",
            [],
            |row| row.get(0),
        )
        .context("Failed to inspect JSONL import receipt schema")?;
    if !receipt_table_exists {
        return Ok(false);
    }

    committed_jsonl_import_receipts_exist(&conn)
}

/// A persisted `sessions` row as read back for a transcript replacement.
struct StoredRow {
    role: String,
    content: String,
    created_at: String,
}

fn same_message(row: &StoredRow, message: &ChatMessage) -> bool {
    row.role == message.role && row.content == message.content
}

/// For each message of `new`, the index of the `old` row whose `created_at`
/// it inherits, or `None` when it is a genuinely new message.
///
/// The synthetic history-trim breadcrumb is identified by explicit
/// provenance (`old_crumb`: the stored flag; `new_crumb`: the incoming flag),
/// never by its text. With both flags set the incoming breadcrumb inherits the
/// time of the stored one, whatever its text. The remaining rows are aligned
/// on the longest run of the old body that equals the start of the new body
/// (append, trim from the start, trim plus delta, and any of these with a
/// changed tail); among equal runs the earliest drops the fewest old rows.
/// Costs O(old + new).
fn stamp_sources(
    old: &[StoredRow],
    new: &[ChatMessage],
    old_crumb: bool,
    new_crumb: bool,
) -> Vec<Option<usize>> {
    let old_off = usize::from(old_crumb && !old.is_empty());
    let new_off = usize::from(new_crumb && !new.is_empty());
    let (old_body, new_body) = (&old[old_off..], &new[new_off..]);
    let (dropped, kept) = longest_prefix_run(old_body, new_body);
    let mut sources = vec![None; new.len()];
    if old_off == 1 && new_off == 1 {
        // A breadcrumb that is kept keeps its own time.
        sources[0] = Some(0);
    }
    for j in 0..kept {
        sources[new_off + j] = Some(old_off + dropped + j);
    }
    sources
}

/// Start and length of the longest run of `old` that equals a prefix of `new`
/// (KMP). On equal lengths the earliest run wins, which drops the fewest rows.
fn longest_prefix_run(old: &[StoredRow], new: &[ChatMessage]) -> (usize, usize) {
    if new.is_empty() || old.is_empty() {
        return (0, 0);
    }
    let same = |a: &ChatMessage, b: &ChatMessage| a.role == b.role && a.content == b.content;
    let mut failure = vec![0usize; new.len()];
    let mut k = 0;
    for i in 1..new.len() {
        while k > 0 && !same(&new[i], &new[k]) {
            k = failure[k - 1];
        }
        if same(&new[i], &new[k]) {
            k += 1;
        }
        failure[i] = k;
    }
    let (mut best_start, mut best_len, mut matched) = (0, 0, 0);
    for (end, row) in old.iter().enumerate() {
        if matched == new.len() {
            matched = failure[matched - 1];
        }
        while matched > 0 && !same_message(row, &new[matched]) {
            matched = failure[matched - 1];
        }
        if same_message(row, &new[matched]) {
            matched += 1;
        }
        if matched > best_len {
            (best_start, best_len) = (end + 1 - matched, matched);
        }
    }
    (best_start, best_len)
}

/// Whether every old row stays where it is, so that only the tail of `new`
/// has to be inserted. With both breadcrumb flags set the breadcrumb row must
/// also be unchanged, otherwise keeping it would keep its old text.
fn keeps_every_old_row_in_place(
    old: &[StoredRow],
    new: &[ChatMessage],
    sources: &[Option<usize>],
    old_crumb: bool,
    new_crumb: bool,
) -> bool {
    let crumb_unchanged = !(old_crumb && new_crumb)
        || old
            .first()
            .zip(new.first())
            .is_some_and(|(row, message)| same_message(row, message));
    crumb_unchanged
        && old.len() <= new.len()
        && sources
            .iter()
            .take(old.len())
            .enumerate()
            .all(|(i, source)| *source == Some(i))
}

/// One statement, so the transition is atomic: every turn still marked
/// running becomes an error, keeping its turn id.
const SETTLE_RUNNING_TURNS_SQL: &str = "UPDATE session_metadata \
     SET state = 'error', turn_started_at = NULL WHERE state = 'running'";

#[cfg(any(feature = "session-messages", test))]
const SESSION_INBOX_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS session_messages (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    delivery_id        TEXT NOT NULL UNIQUE,
    source_session_key TEXT NOT NULL,
    target_session_key TEXT NOT NULL,
    body               TEXT NOT NULL,
    accepted_at        TEXT NOT NULL,
    source_agent_alias TEXT,
    target_agent_alias TEXT,
    binding            TEXT,
    admitted_at        TEXT
);
CREATE INDEX IF NOT EXISTS idx_session_messages_pending
    ON session_messages(target_session_key, admitted_at, id);";

impl SqliteSessionBackend {
    /// Where the store for `workspace_dir` lives, whether or not it exists.
    pub fn db_path(workspace_dir: &Path) -> PathBuf {
        workspace_dir.join("sessions").join("sessions.db")
    }

    /// Settle every turn left marked "running" in the store under
    /// `workspace_dir` as "error", in one atomic statement, and return how
    /// many there were. The turn id stays on the session so a client can
    /// tell which turn ended, the session's messages are untouched, and
    /// nothing is restarted. The store is not opened as a backend: none is
    /// created, and an existing one gets this one statement and nothing
    /// else (no schema work, no import). A store from before run state was
    /// tracked has nothing to settle.
    ///
    /// A "running" row only says a turn started; it cannot say the process
    /// that ran it is still alive. Only a process that has just become the
    /// sole owner of the data directory knows that none is, so only that
    /// process may call this, once, before it admits any turn of its own:
    /// the startup path reaches it through `recover_abandoned_session_turns`,
    /// behind the once-per-process claim. Opening a backend never does it
    /// implicitly, and no backend handle exposes it.
    pub fn recover_abandoned_turns_at(workspace_dir: &Path) -> std::io::Result<usize> {
        let db_path = Self::db_path(workspace_dir);
        // Only a store that is known to be absent has nothing to settle. One
        // that cannot be examined is an error for the caller to report.
        if !db_path.try_exists()? {
            return Ok(0);
        }
        let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(std::io::Error::other)?;
        let tracks_run_state = conn
            .query_row(
                "SELECT 1 FROM pragma_table_info('session_metadata') WHERE name = 'state'",
                [],
                |_| Ok(()),
            )
            .optional()
            .map_err(std::io::Error::other)?
            .is_some();
        if !tracks_run_state {
            return Ok(0);
        }
        conn.execute(SETTLE_RUNNING_TURNS_SQL, [])
            .map_err(std::io::Error::other)
    }

    /// Open or create the sessions database.
    ///
    /// A daemon's gateway, channels and RPC plane each open this database
    /// when they start, so on a fresh data dir their first opens race. The
    /// switch to WAL is retried while another opener holds the file, and the
    /// schema and column migration run in one IMMEDIATE transaction: a later
    /// opener waits for the first and then finds every column in place.
    pub fn new(workspace_dir: &Path) -> Result<Self> {
        let db_path = Self::db_path(workspace_dir);
        let sessions_dir = workspace_dir.join("sessions");
        std::fs::create_dir_all(&sessions_dir).context("Failed to create sessions directory")?;

        let mut conn = Connection::open(&db_path)
            .with_context(|| format!("Failed to open session DB: {}", db_path.display()))?;
        conn.busy_timeout(OPEN_BUSY_TIMEOUT)
            .context("Failed to set the session DB busy timeout")?;

        Self::enable_wal(&conn)?;
        conn.execute_batch(
            "PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA mmap_size = 4194304;
             PRAGMA busy_timeout = 5000;",
        )?;

        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("Failed to lock the session DB for schema setup")?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS sessions (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                session_key TEXT NOT NULL,
                role        TEXT NOT NULL,
                content     TEXT NOT NULL,
                created_at  TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_sessions_key ON sessions(session_key);
             CREATE INDEX IF NOT EXISTS idx_sessions_key_id ON sessions(session_key, id);

             CREATE TABLE IF NOT EXISTS session_metadata (
                session_key  TEXT PRIMARY KEY,
                created_at   TEXT NOT NULL,
                last_activity TEXT NOT NULL,
                message_count INTEGER NOT NULL DEFAULT 0,
                name         TEXT
             );

             CREATE TABLE IF NOT EXISTS session_prompts (
                session_key TEXT NOT NULL REFERENCES session_metadata(session_key) ON DELETE CASCADE,
                prompt_id TEXT NOT NULL,
                content TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                prompt_incarnation TEXT,
                PRIMARY KEY (session_key, prompt_id)
             );

             CREATE TABLE IF NOT EXISTS jsonl_import_receipts (
                source_name  TEXT PRIMARY KEY,
                session_key  TEXT NOT NULL,
                source_hash  TEXT NOT NULL,
                source_len   INTEGER NOT NULL,
                imported_at  TEXT NOT NULL
             );

             CREATE VIRTUAL TABLE IF NOT EXISTS sessions_fts USING fts5(
                session_key, content, content=sessions, content_rowid=id
             );

             CREATE TRIGGER IF NOT EXISTS sessions_ai AFTER INSERT ON sessions BEGIN
                INSERT INTO sessions_fts(rowid, session_key, content)
                VALUES (new.id, new.session_key, new.content);
             END;
             CREATE TRIGGER IF NOT EXISTS sessions_ad AFTER DELETE ON sessions BEGIN
                INSERT INTO sessions_fts(sessions_fts, rowid, session_key, content)
                VALUES ('delete', old.id, old.session_key, old.content);
             END;
             CREATE TRIGGER IF NOT EXISTS sessions_au AFTER UPDATE ON sessions BEGIN
                INSERT INTO sessions_fts(sessions_fts, rowid, session_key, content)
                VALUES ('delete', old.id, old.session_key, old.content);
                INSERT INTO sessions_fts(rowid, session_key, content)
                VALUES (new.id, new.session_key, new.content);
             END;",
        )
        .context("Failed to initialize session schema")?;

        #[cfg(feature = "session-messages")]
        {
            tx.execute_batch(SESSION_INBOX_SCHEMA)
                .context("Failed to initialize session inbox schema")?;
            let has_binding: bool = tx.query_row(
                "SELECT COUNT(*) > 0 FROM pragma_table_info('session_messages') WHERE name = 'binding'",
                [],
                |row| row.get(0),
            )?;
            if !has_binding {
                tx.execute("ALTER TABLE session_messages ADD COLUMN binding TEXT", [])?;
            }
        }

        for (column, ddl) in [
            ("name", "ALTER TABLE session_metadata ADD COLUMN name TEXT"),
            (
                "state",
                "ALTER TABLE session_metadata ADD COLUMN state TEXT NOT NULL DEFAULT 'idle'",
            ),
            (
                "turn_id",
                "ALTER TABLE session_metadata ADD COLUMN turn_id TEXT",
            ),
            (
                "turn_started_at",
                "ALTER TABLE session_metadata ADD COLUMN turn_started_at TEXT",
            ),
            (
                "agent_alias",
                "ALTER TABLE session_metadata ADD COLUMN agent_alias TEXT",
            ),
            (
                "channel_id",
                "ALTER TABLE session_metadata ADD COLUMN channel_id TEXT",
            ),
            (
                "room_id",
                "ALTER TABLE session_metadata ADD COLUMN room_id TEXT",
            ),
            (
                "sender_id",
                "ALTER TABLE session_metadata ADD COLUMN sender_id TEXT",
            ),
            (
                "trim_breadcrumb",
                "ALTER TABLE session_metadata ADD COLUMN trim_breadcrumb INTEGER",
            ),
            (
                "principal_id",
                "ALTER TABLE session_metadata ADD COLUMN principal_id TEXT",
            ),
            (
                "title",
                "ALTER TABLE session_metadata ADD COLUMN title TEXT",
            ),
            (
                "transcript_generation",
                "ALTER TABLE session_metadata ADD COLUMN transcript_generation INTEGER NOT NULL DEFAULT 0",
            ),
        ] {
            Self::ensure_metadata_column(&tx, column, ddl)?;
        }
        Self::reconcile_prompt_ownership(&tx)
            .context("Failed to reconcile durable session prompt ownership")?;
        for (index, ddl) in [
            (
                "idx_session_metadata_agent_alias",
                "CREATE INDEX IF NOT EXISTS idx_session_metadata_agent_alias \
                 ON session_metadata(agent_alias)",
            ),
            (
                "idx_session_metadata_channel_id",
                "CREATE INDEX IF NOT EXISTS idx_session_metadata_channel_id \
                 ON session_metadata(channel_id)",
            ),
            (
                "idx_session_metadata_room_id",
                "CREATE INDEX IF NOT EXISTS idx_session_metadata_room_id \
                 ON session_metadata(room_id)",
            ),
            (
                "idx_session_metadata_sender_id",
                "CREATE INDEX IF NOT EXISTS idx_session_metadata_sender_id \
                 ON session_metadata(sender_id)",
            ),
            (
                "idx_session_metadata_principal_id",
                "CREATE INDEX IF NOT EXISTS idx_session_metadata_principal_id \
                 ON session_metadata(principal_id)",
            ),
            (
                "idx_sessions_created_at_id",
                "CREATE INDEX IF NOT EXISTS idx_sessions_created_at_id \
                 ON sessions(created_at DESC, id DESC)",
            ),
        ] {
            tx.execute(ddl, [])
                .with_context(|| format!("Failed to create session index {index}"))?;
        }
        tx.commit().context("Failed to commit the session schema")?;

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Switch the database to WAL, retrying while another connection holds it.
    ///
    /// A second first-time opener of a fresh file can get `SQLITE_BUSY` from
    /// the journal-mode change at once: SQLite skips the busy handler where
    /// waiting could deadlock, so the busy timeout alone does not cover it.
    fn enable_wal(conn: &Connection) -> Result<()> {
        let deadline = std::time::Instant::now() + OPEN_BUSY_TIMEOUT;
        let mut pause = std::time::Duration::from_millis(5);
        loop {
            match conn.query_row("PRAGMA journal_mode = WAL", [], |row| {
                row.get::<_, String>(0)
            }) {
                Ok(_) => return Ok(()),
                Err(rusqlite::Error::SqliteFailure(error, _))
                    if error.code == rusqlite::ErrorCode::DatabaseBusy
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(std::time::Duration::from_millis(100));
                }
                Err(error) => {
                    return Err(error).context("Failed to switch the session DB to WAL");
                }
            }
        }
    }

    fn ensure_metadata_column(conn: &Connection, column: &str, ddl: &str) -> Result<()> {
        let present: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM pragma_table_info('session_metadata') \
                 WHERE name = ?1",
                params![column],
                |row| row.get(0),
            )
            .with_context(|| format!("Failed to inspect session metadata column {column}"))?;
        if !present {
            conn.execute(ddl, [])
                .with_context(|| format!("Failed to add session metadata column {column}"))?;
        }
        Ok(())
    }

    // Recipient deletion remains effective even in a build without messaging.
    // A never-enabled database has no inbox; a failed delete must roll back.
    fn delete_session_inbox_on(conn: &Connection, key: &str) -> rusqlite::Result<()> {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'session_messages')",
            [],
            |row| row.get(0),
        )?;
        if exists {
            conn.execute(
                "DELETE FROM session_messages WHERE target_session_key = ?1",
                params![key],
            )?;
        }
        Ok(())
    }

    #[cfg(feature = "session-messages")]
    fn check_session_message_identity_on(
        conn: &Connection,
        key: &str,
        owner: Option<&str>,
        alias: Option<&str>,
        created_at: DateTime<Utc>,
        historical_sender: bool,
    ) -> std::io::Result<()> {
        let identity: Option<(Option<String>, Option<String>, String)> = conn
            .query_row(
                "SELECT principal_id, agent_alias, created_at FROM session_metadata WHERE session_key = ?1",
                params![key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(std::io::Error::other)?;
        let Some((actual_owner, actual_alias, actual_created)) = identity else {
            return if historical_sender {
                Ok(())
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "message session does not exist",
                ))
            };
        };
        let actual_created =
            DateTime::parse_from_rfc3339(&actual_created).map_err(std::io::Error::other)?;
        if historical_sender && actual_created != created_at {
            return Ok(());
        }
        if alias.is_none()
            || actual_owner.as_deref() != owner
            || actual_alias.as_deref() != alias
            || actual_created != created_at
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "session message ownership or identity changed",
            ));
        }
        Ok(())
    }

    #[cfg(feature = "session-messages")]
    fn session_message_binding_on<'a>(
        conn: &Connection,
        message: &'a zeroclaw_api::session_message::SessionMessage,
    ) -> std::io::Result<&'a zeroclaw_api::session_message::SessionMessageBinding> {
        let binding = message.binding.as_ref().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "session message has no authorized binding",
            )
        })?;
        Self::check_session_message_identity_on(
            conn,
            &message.target_session_key,
            binding.target_owner.as_deref(),
            message.target_agent_alias.as_deref(),
            binding.target_created_at,
            false,
        )?;
        if message.source_agent_alias.is_none() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "session message has no source agent",
            ));
        }
        Ok(binding)
    }

    #[cfg(feature = "session-messages")]
    fn store_session_message_with_authorization(
        &self,
        message: &zeroclaw_api::session_message::SessionMessage,
        authorize: Option<&crate::session_backend::SessionEffectAuthorization<'_>>,
    ) -> std::io::Result<()> {
        let mut conn = self.conn.lock();
        // Serialize with every connection that can replace a session or its
        // ownership. The envelope creates an enqueue identity, never a policy.
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(std::io::Error::other)?;
        let binding = Self::session_message_binding_on(&tx, message)?;
        Self::check_session_message_identity_on(
            &tx,
            &message.source_session_key,
            binding.source_owner.as_deref(),
            message.source_agent_alias.as_deref(),
            binding.source_created_at,
            false,
        )?;
        let binding_json = serde_json::to_string(binding).map_err(std::io::Error::other)?;
        let _authority = authorize
            .map(|authorize| authorize(binding.source_owner.as_deref()))
            .transpose()?;

        tx.execute(
            "INSERT INTO session_messages (delivery_id, source_session_key, target_session_key, \
             body, accepted_at, source_agent_alias, target_agent_alias, binding, admitted_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                message.delivery_id,
                message.source_session_key,
                message.target_session_key,
                message.body,
                message.accepted_at.to_rfc3339(),
                message.source_agent_alias,
                message.target_agent_alias,
                binding_json,
                message.admitted_at.map(|at| at.to_rfc3339()),
            ],
        )
        .map_err(std::io::Error::other)?;
        tx.commit().map_err(std::io::Error::other)
    }

    #[cfg(feature = "session-messages")]
    fn mark_session_message_admitted_with_authorization(
        &self,
        message: &zeroclaw_api::session_message::SessionMessage,
        authorize: &crate::session_backend::SessionEffectAuthorization<'_>,
    ) -> std::io::Result<bool> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(std::io::Error::other)?;
        // Enqueue verified the source; its accepted identity survives deletion
        // or key reuse. An original sender that still exists must still match.
        let binding = Self::session_message_binding_on(&tx, message)?;
        Self::check_session_message_identity_on(
            &tx,
            &message.source_session_key,
            binding.source_owner.as_deref(),
            message.source_agent_alias.as_deref(),
            binding.source_created_at,
            true,
        )?;
        let binding_json = serde_json::to_string(binding).map_err(std::io::Error::other)?;
        let _authority = authorize(binding.source_owner.as_deref())?;

        let rows = tx
            .execute(
                "UPDATE session_messages SET admitted_at = ?2 \
             WHERE delivery_id = ?1 AND admitted_at IS NULL \
             AND source_session_key = ?3 AND target_session_key = ?4 \
             AND source_agent_alias IS ?5 AND target_agent_alias IS ?6 AND binding = ?7 \
             AND body = ?8 AND accepted_at = ?9",
                params![
                    message.delivery_id,
                    Utc::now().to_rfc3339(),
                    message.source_session_key,
                    message.target_session_key,
                    message.source_agent_alias,
                    message.target_agent_alias,
                    binding_json,
                    message.body,
                    message.accepted_at.to_rfc3339(),
                ],
            )
            .map_err(std::io::Error::other)?;
        tx.commit().map_err(std::io::Error::other)?;
        Ok(rows == 1)
    }

    fn append_on(
        conn: &Connection,
        session_key: &str,
        message: &ChatMessage,
        now: &str,
    ) -> rusqlite::Result<()> {
        conn.execute(
            "INSERT INTO sessions (session_key, role, content, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![session_key, message.role, message.content, now],
        )?;
        conn.execute(
            "INSERT INTO session_metadata (session_key, created_at, last_activity, message_count)
             VALUES (?1, ?2, ?3, 1)
             ON CONFLICT(session_key) DO UPDATE SET
                last_activity = excluded.last_activity,
                message_count = message_count + 1",
            params![session_key, now, now],
        )?;
        Ok(())
    }

    /// Replace the transcript of `session_key` with `messages`, keeping the
    /// `created_at` of every row that survives.
    ///
    /// A row's `created_at` is the time its message was first persisted.
    /// Rather than stamping the whole batch with the time of the write, each
    /// new message inherits the time of the old row it lines up with (see
    /// [`stamp_sources`]); only genuinely new messages get the time of this
    /// write. The common per-turn case (the old transcript is a prefix of the
    /// new one) inserts only the delta and deletes nothing; a trim or any
    /// other change that is not an append deletes and reinserts the
    /// transcript with the inherited times.
    ///
    /// `new_crumb` says whether `messages[0]` is the synthetic history-trim
    /// breadcrumb; `None` means the caller does not change the stored flag, so
    /// the incoming transcript has a breadcrumb exactly when the stored flag
    /// says so. The stored flag is read here, before the caller updates it in
    /// the same transaction.
    ///
    /// Known limits, both pinned by tests:
    /// - Identical messages that cannot be told apart after a trim resolve
    ///   towards dropping the fewest old rows, so a retained row may inherit
    ///   the time of an earlier identical row.
    /// - `new_crumb == true` with no breadcrumb in `messages[0]` makes the
    ///   first row inherit the time of the old first row.
    fn rewrite_messages_on(
        conn: &Connection,
        session_key: &str,
        messages: &[ChatMessage],
        new_crumb: Option<bool>,
    ) -> rusqlite::Result<()> {
        let old_crumb = Self::get_session_trim_breadcrumb_on(conn, session_key)?.unwrap_or(false);
        let new_crumb = new_crumb.unwrap_or(old_crumb);
        let old = Self::load_rows_on(conn, session_key)?;
        let now = Utc::now().to_rfc3339();
        let sources = stamp_sources(&old, messages, old_crumb, new_crumb);
        if keeps_every_old_row_in_place(&old, messages, &sources, old_crumb, new_crumb) {
            Self::insert_rows_on(conn, session_key, &messages[old.len()..], |_| now.as_str())?;
        } else {
            conn.execute(
                "DELETE FROM sessions WHERE session_key = ?1",
                params![session_key],
            )?;
            Self::insert_rows_on(conn, session_key, messages, |i| {
                sources[i].map_or(now.as_str(), |j| old[j].created_at.as_str())
            })?;
        }
        if messages.is_empty() {
            conn.execute(
                "UPDATE session_metadata SET message_count = 0 WHERE session_key = ?1",
                params![session_key],
            )?;
        } else {
            // `last_activity` is the time of THIS write, never an inherited
            // message time.
            conn.execute(
                "INSERT INTO session_metadata (session_key, created_at, last_activity, message_count)
                 VALUES (?1, ?2, ?2, ?3)
                 ON CONFLICT(session_key) DO UPDATE SET
                    last_activity = excluded.last_activity,
                    message_count = excluded.message_count",
                params![session_key, now, messages.len() as i64],
            )?;
        }
        Ok(())
    }

    fn load_messages_on(conn: &Connection, session_key: &str) -> std::io::Result<Vec<ChatMessage>> {
        Ok(Self::load_rows_on(conn, session_key)
            .map_err(std::io::Error::other)?
            .into_iter()
            .map(|row| ChatMessage {
                role: row.role,
                content: row.content,
            })
            .collect())
    }

    fn load_rows_on(conn: &Connection, session_key: &str) -> rusqlite::Result<Vec<StoredRow>> {
        let mut stmt = conn.prepare_cached(
            "SELECT role, content, created_at FROM sessions WHERE session_key = ?1 ORDER BY id ASC",
        )?;
        stmt.query_map(params![session_key], |row| {
            Ok(StoredRow {
                role: row.get(0)?,
                content: row.get(1)?,
                created_at: row.get(2)?,
            })
        })?
        .collect()
    }

    fn insert_rows_on<'a>(
        conn: &Connection,
        session_key: &str,
        messages: &[ChatMessage],
        created_at: impl Fn(usize) -> &'a str,
    ) -> rusqlite::Result<()> {
        let mut stmt = conn.prepare_cached(
            "INSERT INTO sessions (session_key, role, content, created_at)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (i, message) in messages.iter().enumerate() {
            stmt.execute(params![
                session_key,
                message.role,
                message.content,
                created_at(i)
            ])?;
        }
        Ok(())
    }

    fn get_session_trim_breadcrumb_on(
        conn: &Connection,
        session_key: &str,
    ) -> rusqlite::Result<Option<bool>> {
        Ok(conn
            .query_row(
                "SELECT trim_breadcrumb FROM session_metadata WHERE session_key = ?1",
                params![session_key],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten()
            .map(|n| n != 0))
    }

    fn set_session_trim_breadcrumb_on(
        conn: &Connection,
        session_key: &str,
        present: bool,
    ) -> rusqlite::Result<()> {
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO session_metadata (session_key, created_at, last_activity, message_count, trim_breadcrumb)
             VALUES (?1, ?2, ?3, 0, ?4)
             ON CONFLICT(session_key) DO UPDATE SET trim_breadcrumb = excluded.trim_breadcrumb",
            params![session_key, now, now, i64::from(present)],
        )?;
        Ok(())
    }

    fn source_fingerprint(path: &Path, name: &str) -> Result<(String, i64)> {
        let mut file = std::fs::File::open(path)
            .with_context(|| format!("Failed to open JSONL session {name}"))?;
        let mut hasher = Sha256::new();
        let mut source_len = 0_i64;
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let read = file
                .read(&mut buffer)
                .with_context(|| format!("Failed to read JSONL session {name}"))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            source_len = source_len
                .checked_add(i64::try_from(read).expect("buffer length fits in i64"))
                .with_context(|| format!("JSONL session {name} is too large to import"))?;
        }
        Ok((format!("{:x}", hasher.finalize()), source_len))
    }

    /// Migrate JSONL session files into SQLite. Renames migrated files to `.jsonl.migrated`.
    pub fn migrate_from_jsonl(&self, workspace_dir: &Path) -> Result<usize> {
        self.migrate_from_jsonl_with_archive(workspace_dir, |from, to, expected| {
            Self::archive_staged_jsonl(from, to, expected)
        })
    }

    fn archive_staged_jsonl(
        staged_path: &Path,
        migrated_path: &Path,
        expected: &(String, i64),
    ) -> Result<()> {
        std::fs::hard_link(staged_path, migrated_path).with_context(|| {
            format!(
                "Failed to create no-clobber JSONL archive {}",
                migrated_path.display()
            )
        })?;
        Self::sync_parent_directory(migrated_path)?;
        let archive_name = migrated_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("archive");
        if &Self::source_fingerprint(migrated_path, archive_name)? != expected {
            let _ = std::fs::remove_file(migrated_path);
            bail!("JSONL archive changed during filesystem handoff");
        }
        std::fs::remove_file(staged_path).with_context(|| {
            format!(
                "Failed to remove staged JSONL source {}",
                staged_path.display()
            )
        })?;
        Self::sync_parent_directory(staged_path)?;
        Ok(())
    }

    fn sync_parent_directory(path: &Path) -> Result<()> {
        #[cfg(unix)]
        {
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            std::fs::File::open(parent)
                .with_context(|| {
                    format!(
                        "Failed to open JSONL session directory for sync: {}",
                        parent.display()
                    )
                })?
                .sync_all()
                .with_context(|| {
                    format!(
                        "Failed to sync JSONL session directory: {}",
                        parent.display()
                    )
                })?;
        }
        #[cfg(not(unix))]
        let _ = path;
        Ok(())
    }

    fn sync_staged_jsonl(path: &Path, name: &str) -> Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        options.write(true);
        options
            .open(path)
            .with_context(|| format!("Failed to open staged JSONL session {name} for sync"))?
            .sync_all()
            .with_context(|| format!("Failed to sync staged JSONL session {name}"))
    }

    fn restore_uncommitted_jsonl(staged_path: &Path, live_path: &Path) -> Result<()> {
        if live_path.exists() {
            bail!(
                "Refusing to replace JSONL session created while {} was staged",
                live_path.display()
            );
        }
        std::fs::rename(staged_path, live_path).with_context(|| {
            format!(
                "Failed to restore empty JSONL session {}",
                live_path.display()
            )
        })
    }

    fn import_receipt(
        conn: &Connection,
        source_name: &str,
    ) -> Result<Option<(String, String, i64)>> {
        conn.query_row(
            "SELECT session_key, source_hash, source_len FROM jsonl_import_receipts \
             WHERE source_name = ?1",
            params![source_name],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()
        .with_context(|| format!("Failed to inspect JSONL import receipt for {source_name}"))
    }

    fn reconcile_failed_import<R>(
        &self,
        sessions_dir: &Path,
        mutation_guard: &mut crate::session_store::MutationState,
        name: &str,
        staged_path: &Path,
        live_path: &Path,
        import_error: anyhow::Error,
        receipt_reader: &mut R,
    ) -> anyhow::Error
    where
        R: FnMut(&Connection, &str) -> Result<Option<(String, String, i64)>>,
    {
        let receipt = {
            let conn = self.conn.lock();
            receipt_reader(&conn, name)
        };
        match receipt {
            Ok(Some(_)) => {
                if let Err(state_error) = crate::session_store::mark_session_directory_migrated(
                    sessions_dir,
                    mutation_guard,
                ) {
                    return anyhow::Error::from(state_error).context(format!(
                        "Failed to deactivate JSONL after committed import for {name}: {import_error:#}"
                    ));
                }
                import_error
            }
            Ok(None) => match Self::restore_uncommitted_jsonl(staged_path, live_path) {
                Ok(()) => import_error,
                Err(restore_error) => restore_error.context(format!(
                    "JSONL import for {name} failed before commit: {import_error:#}"
                )),
            },
            Err(receipt_error) => {
                if let Err(state_error) = crate::session_store::mark_session_directory_migrated(
                    sessions_dir,
                    mutation_guard,
                ) {
                    return anyhow::Error::from(state_error).context(format!(
                        "Failed to deactivate JSONL after uncertain import for {name}; receipt inspection also failed: {receipt_error:#}; import error: {import_error:#}"
                    ));
                }
                receipt_error.context(format!(
                    "Could not determine whether failed JSONL import for {name} committed: {import_error:#}"
                ))
            }
        }
    }

    fn migrate_from_jsonl_with_archive<F>(&self, workspace_dir: &Path, archive: F) -> Result<usize>
    where
        F: FnMut(&Path, &Path, &(String, i64)) -> Result<()>,
    {
        self.migrate_from_jsonl_with_handlers(
            workspace_dir,
            Self::source_fingerprint,
            Self::import_receipt,
            archive,
        )
    }

    fn migrate_from_jsonl_with_handlers<S, R, F>(
        &self,
        workspace_dir: &Path,
        mut fingerprint: S,
        mut failed_receipt: R,
        mut archive: F,
    ) -> Result<usize>
    where
        S: FnMut(&Path, &str) -> Result<(String, i64)>,
        R: FnMut(&Connection, &str) -> Result<Option<(String, String, i64)>>,
        F: FnMut(&Path, &Path, &(String, i64)) -> Result<()>,
    {
        let sessions_dir = workspace_dir.join("sessions");
        let mutation_lock = crate::session_store::mutation_lock_for(&sessions_dir)
            .context("Failed to acquire JSONL session mutation lock")?;
        let mut mutation_guard = mutation_lock.lock();
        let receipt_inventory = committed_jsonl_import_receipts_exist(&self.conn.lock());
        let has_committed_import: bool = match receipt_inventory {
            Ok(has_committed_import) => has_committed_import,
            Err(receipt_error) => {
                crate::session_store::mark_session_directory_receipt_state_uncertain(
                    &mut mutation_guard,
                );
                return Err(receipt_error)
                    .context("Failed to inspect committed JSONL import receipts");
            }
        };
        if has_committed_import {
            crate::session_store::mark_session_directory_migrated(
                &sessions_dir,
                &mut mutation_guard,
            )
            .context("Failed to restore JSONL migration state from committed receipts")?;
        } else {
            crate::session_store::clear_session_directory_receipt_state_uncertain(
                &mut mutation_guard,
            );
        }
        let entries = std::fs::read_dir(&sessions_dir)
            .context("Failed to enumerate JSONL sessions for SQLite migration")?;

        let mut candidates: Vec<(String, String, PathBuf, PathBuf, PathBuf, bool)> = Vec::new();
        for entry in entries {
            let entry = entry.context("Failed to inspect JSONL session directory entry")?;
            let file_name = entry.file_name();
            let file_path = Path::new(&file_name);
            let is_live = file_path
                .extension()
                .is_some_and(|extension| extension == "jsonl");
            let is_staged = file_path
                .extension()
                .is_some_and(|extension| extension == "importing")
                && file_path
                    .file_stem()
                    .and_then(|stem| Path::new(stem).extension())
                    .is_some_and(|extension| extension == "jsonl");
            if !is_live && !is_staged {
                continue;
            }
            let name = file_name.into_string().map_err(|_| {
                anyhow::Error::msg(format!(
                    "JSONL migration candidate has a non-UTF-8 filename: {}",
                    entry.path().display()
                ))
            })?;
            let (source_name, staged) = if let Some(source_name) = name.strip_suffix(".importing") {
                if !source_name.ends_with(".jsonl") {
                    continue;
                }
                (source_name.to_owned(), true)
            } else if name.ends_with(".jsonl") {
                (name, false)
            } else {
                continue;
            };
            let key = source_name
                .strip_suffix(".jsonl")
                .expect("candidate suffix checked")
                .to_owned();
            candidates.push((
                source_name.clone(),
                key,
                sessions_dir.join(&source_name),
                sessions_dir.join(format!("{source_name}.importing")),
                sessions_dir.join(format!("{source_name}.migrated")),
                staged,
            ));
        }
        candidates.sort_by(|left, right| right.5.cmp(&left.5).then(left.0.cmp(&right.0)));

        let mut migrated = 0;
        for (name, key, live_path, staged_path, migrated_path, staged) in candidates {
            let candidate_may_have_committed_receipt = staged && has_committed_import;
            if staged {
                if live_path.exists() {
                    bail!(
                        "Refusing ambiguous JSONL migration with both {} and {}",
                        live_path.display(),
                        staged_path.display()
                    );
                }
            } else {
                if staged_path.exists() {
                    bail!(
                        "Refusing ambiguous JSONL migration with both {} and {}",
                        live_path.display(),
                        staged_path.display()
                    );
                }
                if migrated_path.exists() {
                    bail!(
                        "Refusing to replace existing migrated JSONL session {}",
                        migrated_path.display()
                    );
                }
                std::fs::rename(&live_path, &staged_path)
                    .with_context(|| format!("Failed to stage JSONL session {name} for import"))?;
            }

            let prepared_source = (|| -> Result<(String, i64)> {
                Self::sync_staged_jsonl(&staged_path, &name)?;
                Self::sync_parent_directory(&staged_path)?;
                fingerprint(&staged_path, &name)
            })();
            let (source_hash, source_len) = match prepared_source {
                Ok(fingerprint) => fingerprint,
                Err(import_error) => {
                    if candidate_may_have_committed_receipt {
                        return Err(self.reconcile_failed_import(
                            &sessions_dir,
                            &mut mutation_guard,
                            &name,
                            &staged_path,
                            &live_path,
                            import_error,
                            &mut failed_receipt,
                        ));
                    }
                    return match Self::restore_uncommitted_jsonl(&staged_path, &live_path) {
                        Ok(()) => Err(import_error),
                        Err(restore_error) => Err(restore_error.context(format!(
                            "JSONL staging preparation for {name} failed before import: {import_error:#}"
                        ))),
                    };
                }
            };
            let expected = (source_hash.clone(), source_len);
            let mut conn = self.conn.lock();
            if let Err(sync_error) = conn.execute_batch("PRAGMA synchronous = FULL;") {
                drop(conn);
                if candidate_may_have_committed_receipt {
                    return Err(self.reconcile_failed_import(
                        &sessions_dir,
                        &mut mutation_guard,
                        &name,
                        &staged_path,
                        &live_path,
                        sync_error.into(),
                        &mut failed_receipt,
                    ));
                }
                return match Self::restore_uncommitted_jsonl(&staged_path, &live_path) {
                    Ok(()) => Err(sync_error).with_context(|| {
                        format!("Failed to enable durable JSONL import for {name}")
                    }),
                    Err(restore_error) => Err(restore_error.context(format!(
                        "Failed to restore JSONL session {name} after durable import setup failed: {sync_error}"
                    ))),
                };
            }
            let mut receipt_observed_or_commit_attempted = candidate_may_have_committed_receipt;
            let import_result = (|| -> Result<()> {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .with_context(|| {
                        format!("Failed to start JSONL import transaction for {name}")
                    })?;
                let receipt = Self::import_receipt(&tx, &name)?;

                if let Some((receipt_key, receipt_hash, receipt_len)) = receipt {
                    receipt_observed_or_commit_attempted = true;
                    if receipt_key != key
                        || receipt_hash != source_hash
                        || receipt_len != source_len
                    {
                        bail!("JSONL session {name} does not match its committed import receipt");
                    }
                    tx.commit().with_context(|| {
                        format!("Failed to finish JSONL receipt check for {name}")
                    })?;
                    return Ok(());
                }

                let existing_state: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM sessions WHERE session_key = ?1) \
                         OR EXISTS(SELECT 1 FROM session_metadata WHERE session_key = ?1)",
                        params![key],
                        |row| row.get(0),
                    )
                    .with_context(|| {
                        format!("Failed to inspect existing SQLite session state for {key}")
                    })?;
                if existing_state {
                    bail!(
                        "Refusing to import receipt-less JSONL session {name} over existing SQLite session state for {key}"
                    );
                }

                let file = std::fs::File::open(&staged_path)
                    .with_context(|| format!("Failed to open staged JSONL session {name}"))?;
                let now = Utc::now().to_rfc3339();
                let mut inserted = 0_i64;
                let mut has_non_whitespace_source = false;
                {
                    let mut insert = tx
                        .prepare(
                            "INSERT INTO sessions (session_key, role, content, created_at) \
                             VALUES (?1, ?2, ?3, ?4)",
                        )
                        .with_context(|| format!("Failed to prepare JSONL import for {name}"))?;
                    for line in io::BufReader::new(file).split(b'\n') {
                        let line = line.with_context(|| {
                            format!("Failed to read staged JSONL session {name}")
                        })?;
                        let line = match std::str::from_utf8(&line) {
                            Ok(line) => line.trim(),
                            Err(_) => {
                                has_non_whitespace_source = true;
                                continue;
                            }
                        };
                        if line.is_empty() {
                            continue;
                        }
                        has_non_whitespace_source = true;
                        let Ok(message) = serde_json::from_str::<ChatMessage>(line) else {
                            continue;
                        };
                        insert
                            .execute(params![key, message.role, message.content, now])
                            .with_context(|| format!("Failed to import JSONL session {name}"))?;
                        inserted += 1;
                    }
                }

                if inserted == 0 && has_non_whitespace_source {
                    bail!("JSONL session {name} contains no valid messages to import");
                }
                // Carry the JSONL sidecar's explicit breadcrumb provenance
                // into the same transaction as the messages it describes,
                // so a backend switch cannot drop a recorded `true`/`false`
                // and let a later restore fall back to inferring ownership
                // from message text.
                // Only an exact one-byte `b"0"` or `b"1"` is a verified
                // reading, matching `SessionStore::get_trim_breadcrumb`: any
                // other content (empty, truncated, extra bytes) is
                // corruption, not a legitimate `false`, and importing it as
                // one would let the migrated session mark an untrimmed
                // transcript as trim-clean.
                let trim_breadcrumb =
                    match std::fs::read(sessions_dir.join(format!("{key}.trim_breadcrumb"))) {
                        Ok(bytes) => match bytes.as_slice() {
                            [b'0'] => Some(false),
                            [b'1'] => Some(true),
                            _ => {
                                bail!(
                                    "corrupt trim breadcrumb sidecar for JSONL session {name}: \
                                     expected a single b'0' or b'1' byte, got {} byte(s)",
                                    bytes.len()
                                );
                            }
                        },
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                        Err(e) => {
                            return Err(anyhow::Error::new(e).context(format!(
                                "Failed to read trim breadcrumb sidecar for JSONL session {name}"
                            )));
                        }
                    };
                tx.execute(
                    "INSERT INTO session_metadata \
                     (session_key, created_at, last_activity, message_count, trim_breadcrumb) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![key, now, now, inserted, trim_breadcrumb.map(i64::from)],
                )
                .with_context(|| format!("Failed to record metadata for JSONL session {name}"))?;
                tx.execute(
                    "INSERT INTO jsonl_import_receipts \
                     (source_name, session_key, source_hash, source_len, imported_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![name, key, source_hash, source_len, now],
                )
                .with_context(|| format!("Failed to record JSONL import receipt for {name}"))?;
                receipt_observed_or_commit_attempted = true;
                tx.commit()
                    .with_context(|| format!("Failed to commit JSONL import for {name}"))?;
                Ok(())
            })();
            let normal_sync_result = conn
                .execute_batch("PRAGMA synchronous = NORMAL;")
                .context("Failed to restore normal SQLite synchronization mode");

            if let Err(import_error) = import_result {
                drop(conn);
                let import_error = match normal_sync_result {
                    Ok(()) => import_error,
                    Err(sync_error) => sync_error.context(format!(
                        "JSONL import for {name} also failed: {import_error:#}"
                    )),
                };
                if receipt_observed_or_commit_attempted {
                    return Err(self.reconcile_failed_import(
                        &sessions_dir,
                        &mut mutation_guard,
                        &name,
                        &staged_path,
                        &live_path,
                        import_error,
                        &mut failed_receipt,
                    ));
                }
                return match Self::restore_uncommitted_jsonl(&staged_path, &live_path) {
                    Ok(()) => Err(import_error),
                    Err(restore_error) => Err(restore_error.context(format!(
                        "JSONL import for {name} failed before commit: {import_error:#}"
                    ))),
                };
            }
            if let Err(sync_error) = normal_sync_result {
                crate::session_store::mark_session_directory_migrated(
                    &sessions_dir,
                    &mut mutation_guard,
                )
                .context("Failed to deactivate JSONL after committed SQLite import")?;
                drop(conn);
                return Err(sync_error).with_context(|| {
                    format!("JSONL import for {name} committed before sync mode restore failed")
                });
            }
            crate::session_store::mark_session_directory_migrated(
                &sessions_dir,
                &mut mutation_guard,
            )
            .context("Failed to deactivate JSONL after committed SQLite import")?;
            drop(conn);

            if migrated_path.exists() {
                if Self::source_fingerprint(&migrated_path, &name)? != expected {
                    bail!(
                        "Refusing incompatible migrated JSONL session {}",
                        migrated_path.display()
                    );
                }
                Self::sync_parent_directory(&migrated_path)?;
                std::fs::remove_file(&staged_path)
                    .with_context(|| format!("Failed to finish staged JSONL handoff for {name}"))?;
                Self::sync_parent_directory(&staged_path)?;
            } else {
                archive(&staged_path, &migrated_path, &expected)
                    .with_context(|| format!("Failed to archive imported JSONL session {name}"))?;
            }
            if live_path.exists() {
                bail!(
                    "JSONL session {} reappeared during migration",
                    live_path.display()
                );
            }
            migrated += 1;
        }

        Ok(migrated)
    }
}

impl SqliteSessionBackend {
    /// Bind legacy rows only at open without claiming their original lifetime.
    /// Bound mismatches are provably stale, including rows left by writers
    /// without connection-local foreign-key enforcement. An immediate
    /// schema transaction serializes detection, adoption and stale-row cleanup
    /// with the rest of store initialization; only the caller commits it.
    fn reconcile_prompt_ownership(tx: &rusqlite::Transaction<'_>) -> Result<()> {
        // Serialize the parent-column check with its addition too: concurrent
        // upgrade opens must not race before ownership reconciliation begins.
        Self::ensure_metadata_column(
            tx,
            "prompt_incarnation",
            "ALTER TABLE session_metadata ADD COLUMN prompt_incarnation TEXT",
        )?;
        // Metadata remains the canonical owner, including empty sessions
        // created by routing or import; no process-local generation registry.
        tx.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS session_metadata_prompt_owner
             AFTER INSERT ON session_metadata WHEN new.prompt_incarnation IS NULL BEGIN
                UPDATE session_metadata SET prompt_incarnation = lower(hex(randomblob(16)))
                WHERE session_key = new.session_key;
             END;
             UPDATE session_metadata SET prompt_incarnation = lower(hex(randomblob(16)))
             WHERE prompt_incarnation IS NULL;",
        )?;
        let has_binding: bool = tx.query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info('session_prompts')
             WHERE name = 'prompt_incarnation'",
            [],
            |row| row.get(0),
        )?;
        if !has_binding {
            tx.execute_batch("ALTER TABLE session_prompts ADD COLUMN prompt_incarnation TEXT")?;
        }
        // Remove genuine orphans before adoption so the UPDATE never depends
        // on foreign-key checks for rows whose parent is already absent.
        tx.execute_batch(
            "DELETE FROM session_prompts WHERE NOT EXISTS (
                SELECT 1 FROM session_metadata AS m
                WHERE m.session_key = session_prompts.session_key
             );
             UPDATE session_prompts SET prompt_incarnation = (
                SELECT m.prompt_incarnation FROM session_metadata AS m
                WHERE m.session_key = session_prompts.session_key
             ) WHERE prompt_incarnation IS NULL;
             DELETE FROM session_prompts WHERE prompt_incarnation IS NOT (
                SELECT m.prompt_incarnation FROM session_metadata AS m
                WHERE m.session_key = session_prompts.session_key
             );",
        )?;
        Ok(())
    }

    fn prompt_owner_on(
        conn: &Connection,
        session_key: &str,
    ) -> std::io::Result<SessionPromptOwner> {
        let incarnation = conn
            .query_row(
                "SELECT prompt_incarnation FROM session_metadata WHERE session_key = ?1",
                params![session_key],
                |row| row.get(0),
            )
            .optional()
            .map_err(std::io::Error::other)?
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "session prompt owner no longer exists",
                )
            })?;
        Ok(SessionPromptOwner {
            session_key: session_key.to_owned(),
            incarnation,
        })
    }

    fn require_prompt_owner_on(
        conn: &Connection,
        owner: &SessionPromptOwner,
    ) -> std::io::Result<()> {
        let current = Self::prompt_owner_on(conn, &owner.session_key)?;
        if current != *owner {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "session prompt owner was reset or replaced",
            ));
        }
        Ok(())
    }

    fn list_session_prompts_on(
        conn: &Connection,
        session_key: &str,
        incarnation: &str,
    ) -> std::io::Result<Vec<SessionPrompt>> {
        let mut statement = conn
            .prepare("SELECT prompt_id, content, updated_at FROM session_prompts WHERE session_key = ?1 AND prompt_incarnation = ?2 ORDER BY prompt_id ASC")
            .map_err(std::io::Error::other)?;
        statement
            .query_map(params![session_key, incarnation], |row| {
                Ok(SessionPrompt {
                    id: row.get(0)?,
                    content: row.get(1)?,
                    updated_at: row.get(2)?,
                })
            })
            .map_err(std::io::Error::other)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(std::io::Error::other)
    }

    fn set_session_prompt_checked(
        &self,
        session_key: &str,
        id: &str,
        content: &str,
        budget: Option<SessionPromptBudget>,
        owner: Option<&SessionPromptOwner>,
    ) -> std::io::Result<SessionPromptSetOutcome> {
        let (id, content) = validate_prompt(id, content)?;
        let mut conn = self.conn.lock();
        let transaction = conn.transaction().map_err(std::io::Error::other)?;
        let now = Utc::now().to_rfc3339();
        let incarnation = if let Some(owner) = owner {
            Self::require_prompt_owner_on(&transaction, owner)?;
            owner.incarnation.clone()
        } else {
            // Host-side storage calls retain their first-owner creation path.
            // Model tools always supply their admission-bound owner instead.
            transaction
            .execute(
                "INSERT INTO session_metadata (session_key, created_at, last_activity, message_count) \
                 VALUES (?1, ?2, ?2, 0) ON CONFLICT(session_key) DO NOTHING",
                params![session_key, now],
            )
            .map_err(std::io::Error::other)?;
            Self::prompt_owner_on(&transaction, session_key)?.incarnation
        };
        // A foreign-key-disabled writer can leave same-key predecessor rows.
        // Purge them only after checking the current owner, inside this write.
        transaction
            .execute(
                "DELETE FROM session_prompts WHERE session_key = ?1 AND prompt_incarnation IS NOT ?2",
                params![session_key, incarnation],
            )
            .map_err(std::io::Error::other)?;
        let already_exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_prompts WHERE session_key = ?1 AND prompt_id = ?2 AND prompt_incarnation = ?3)", params![session_key, id, incarnation], |row| row.get(0),
        ).map_err(std::io::Error::other)?;
        if !already_exists {
            let count: usize = transaction
                .query_row(
                    "SELECT COUNT(*) FROM session_prompts WHERE session_key = ?1 AND prompt_incarnation = ?2",
                    params![session_key, incarnation],
                    |row| row.get(0),
                )
                .map_err(std::io::Error::other)?;
            if count >= MAX_SESSION_PROMPTS {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "session prompt limit reached",
                ));
            }
        }
        let total_bytes: usize = transaction.query_row(
            "SELECT COALESCE(SUM(length(CAST(content AS BLOB))), 0) FROM session_prompts WHERE session_key = ?1 AND prompt_id <> ?2 AND prompt_incarnation = ?3", params![session_key, id, incarnation], |row| row.get(0),
        ).map_err(std::io::Error::other)?;
        if total_bytes.saturating_add(content.len()) > MAX_SESSION_PROMPTS_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "session prompt aggregate limit reached",
            ));
        }
        if let Some(budget) = budget {
            let mut proposed =
                Self::list_session_prompts_on(&transaction, session_key, &incarnation)?;
            match proposed.iter_mut().find(|prompt| prompt.id == id) {
                Some(prompt) => prompt.content.clone_from(&content),
                None => proposed.push(SessionPrompt {
                    id: id.clone(),
                    content: content.clone(),
                    updated_at: now.clone(),
                }),
            }
            proposed.sort_unstable_by(|left, right| left.id.cmp(&right.id));
            if !budget.permits(&render_session_prompts(&proposed)) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "session prompt collection exceeds the current prompt budget",
                ));
            }
        }
        transaction.execute(
            "INSERT INTO session_prompts (session_key, prompt_id, content, created_at, updated_at, prompt_incarnation) VALUES (?1, ?2, ?3, ?4, ?4, ?5) ON CONFLICT(session_key, prompt_id) DO UPDATE SET content = excluded.content, updated_at = excluded.updated_at",
            params![session_key, id, content, now, incarnation],
        ).map_err(std::io::Error::other)?;
        transaction.commit().map_err(std::io::Error::other)?;
        Ok(if already_exists {
            SessionPromptSetOutcome::Updated
        } else {
            SessionPromptSetOutcome::Created
        })
    }
}

impl SessionBackend for SqliteSessionBackend {
    fn admit_existing_append(
        self: std::sync::Arc<Self>,
        keys: &[&str],
        _lookup: crate::session_backend::AppendKeyLookup,
    ) -> std::io::Result<Option<Box<dyn crate::session_backend::ExistingSessionAppend>>> {
        let selected = {
            let mut conn = self.conn.lock();
            let tx = conn.transaction().map_err(std::io::Error::other)?;
            let keys: Vec<String> = keys.iter().map(|key| (*key).to_owned()).collect();
            deletion_rows(&tx, &keys)?.into_iter().next()
        };
        Ok(selected.map(|(key, _, incarnation)| {
            Box::new(SqliteExistingAppend {
                backend: self,
                key,
                incarnation,
            }) as Box<dyn crate::session_backend::ExistingSessionAppend>
        }))
    }

    fn admit_session_deletion(
        self: std::sync::Arc<Self>,
        candidate_keys: &[&str],
        authorize: &SessionDeletionAuthorization<'_>,
    ) -> std::io::Result<Box<dyn SessionDeletionAdmission>> {
        let mut candidates = Vec::new();
        for key in candidate_keys {
            if !candidates
                .iter()
                .any(|existing: &String| existing.as_str() == *key)
            {
                candidates.push((*key).to_string());
            }
        }
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(std::io::Error::other)?;
        let rows = deletion_rows(&tx, &candidates)?;
        let _authority = if rows.is_empty() {
            None
        } else {
            Some(authorize(&deletion_candidates(&rows))?)
        };
        let selected = unique_deletion_row(rows)?;
        tx.commit().map_err(std::io::Error::other)?;
        drop(conn);
        Ok(Box::new(SqliteDeletionAdmission {
            backend: self,
            candidates,
            selected,
        }))
    }
    fn admit_session_prompt_owner(&self, session_key: &str) -> std::io::Result<SessionPromptOwner> {
        self.admit_session_prompt_owner_authorized(session_key, &|_| Ok(Box::new(())))
    }

    fn admit_session_prompt_owner_authorized(
        &self,
        session_key: &str,
        authorize: &crate::session_backend::SessionEffectAuthorization<'_>,
    ) -> std::io::Result<SessionPromptOwner> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(std::io::Error::other)?;
        let principal: Option<String> = tx
            .query_row(
                "SELECT principal_id FROM session_metadata WHERE session_key = ?1",
                params![session_key],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(std::io::Error::other)?
            .flatten();
        let _authority = authorize(principal.as_deref())?;
        let now = Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO session_metadata (session_key, created_at, last_activity, message_count)
             VALUES (?1, ?2, ?2, 0) ON CONFLICT(session_key) DO NOTHING",
            params![session_key, now],
        )
        .map_err(std::io::Error::other)?;
        let owner = Self::prompt_owner_on(&tx, session_key)?;
        tx.commit().map_err(std::io::Error::other)?;
        Ok(owner)
    }

    fn append_with_session_prompt_owner(
        &self,
        session_key: &str,
        message: &ChatMessage,
    ) -> std::io::Result<SessionPromptOwner> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction().map_err(std::io::Error::other)?;
        Self::append_on(&tx, session_key, message, &Utc::now().to_rfc3339())
            .map_err(std::io::Error::other)?;
        let owner = Self::prompt_owner_on(&tx, session_key)?;
        tx.commit().map_err(std::io::Error::other)?;
        Ok(owner)
    }

    fn list_session_prompts_for_owner(
        &self,
        owner: &SessionPromptOwner,
    ) -> std::io::Result<Vec<SessionPrompt>> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction().map_err(std::io::Error::other)?;
        Self::require_prompt_owner_on(&tx, owner)?;
        let prompts = Self::list_session_prompts_on(&tx, &owner.session_key, &owner.incarnation)?;
        tx.commit().map_err(std::io::Error::other)?;
        Ok(prompts)
    }

    fn set_session_prompt_for_owner(
        &self,
        owner: &SessionPromptOwner,
        id: &str,
        content: &str,
        budget: Option<SessionPromptBudget>,
    ) -> std::io::Result<SessionPromptSetOutcome> {
        self.set_session_prompt_checked(&owner.session_key, id, content, budget, Some(owner))
    }

    fn delete_session_prompt_for_owner(
        &self,
        owner: &SessionPromptOwner,
        id: &str,
    ) -> std::io::Result<bool> {
        let id = validate_prompt_id(id)?;
        let mut conn = self.conn.lock();
        let tx = conn.transaction().map_err(std::io::Error::other)?;
        Self::require_prompt_owner_on(&tx, owner)?;
        let count = tx
            .execute(
                "DELETE FROM session_prompts WHERE session_key = ?1 AND prompt_id = ?2 AND prompt_incarnation = ?3",
                params![owner.session_key, id, owner.incarnation],
            )
            .map_err(std::io::Error::other)?;
        tx.commit().map_err(std::io::Error::other)?;
        Ok(count > 0)
    }

    fn list_session_prompts(&self, session_key: &str) -> std::io::Result<Vec<SessionPrompt>> {
        let conn = self.conn.lock();
        let mut statement = conn
            .prepare(
                "SELECT p.prompt_id, p.content, p.updated_at FROM session_prompts AS p
                 JOIN session_metadata AS m ON m.session_key = p.session_key
                 AND m.prompt_incarnation = p.prompt_incarnation
                 WHERE p.session_key = ?1 ORDER BY p.prompt_id ASC",
            )
            .map_err(std::io::Error::other)?;
        statement
            .query_map(params![session_key], |row| {
                Ok(SessionPrompt {
                    id: row.get(0)?,
                    content: row.get(1)?,
                    updated_at: row.get(2)?,
                })
            })
            .map_err(std::io::Error::other)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(std::io::Error::other)
    }

    fn set_session_prompt(
        &self,
        session_key: &str,
        id: &str,
        content: &str,
    ) -> std::io::Result<SessionPromptSetOutcome> {
        self.set_session_prompt_with_budget(session_key, id, content, None)
    }

    fn set_session_prompt_with_budget(
        &self,
        session_key: &str,
        id: &str,
        content: &str,
        budget: Option<SessionPromptBudget>,
    ) -> std::io::Result<SessionPromptSetOutcome> {
        self.set_session_prompt_checked(session_key, id, content, budget, None)
    }

    fn delete_session_prompt(&self, session_key: &str, id: &str) -> std::io::Result<bool> {
        let id = validate_prompt_id(id)?;
        let conn = self.conn.lock();
        Ok(conn
            .execute(
                "DELETE FROM session_prompts WHERE session_key = ?1 AND prompt_id = ?2
                 AND prompt_incarnation = (SELECT prompt_incarnation FROM session_metadata WHERE session_key = ?1)",
                params![session_key, id],
            )
            .map_err(std::io::Error::other)?
            > 0)
    }

    fn reset_session(&self, session_key: &str) -> std::io::Result<usize> {
        let mut conn = self.conn.lock();
        let transaction = conn.transaction().map_err(std::io::Error::other)?;
        let count = transaction
            .execute(
                "DELETE FROM sessions WHERE session_key = ?1",
                params![session_key],
            )
            .map_err(std::io::Error::other)?;
        transaction
            .execute(
                "DELETE FROM session_prompts WHERE session_key = ?1",
                params![session_key],
            )
            .map_err(std::io::Error::other)?;
        transaction
            .execute(
                "UPDATE session_metadata SET message_count = 0, last_activity = ?1,
             trim_breadcrumb = NULL, title = NULL, prompt_incarnation = lower(hex(randomblob(16))),
             transcript_generation = transcript_generation + 1 WHERE session_key = ?2",
                params![Utc::now().to_rfc3339(), session_key],
            )
            .map_err(std::io::Error::other)?;
        transaction.commit().map_err(std::io::Error::other)?;
        Ok(count)
    }

    fn load(&self, session_key: &str) -> Vec<ChatMessage> {
        let conn = self.conn.lock();
        let mut stmt = match conn
            .prepare("SELECT role, content FROM sessions WHERE session_key = ?1 ORDER BY id ASC")
        {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };

        let rows = match stmt.query_map(params![session_key], |row| {
            Ok(ChatMessage {
                role: row.get(0)?,
                content: row.get(1)?,
            })
        }) {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };

        rows.filter_map(|r| r.ok()).collect()
    }

    /// Like `load`, but a transcript that can't be read, or a row that can't be
    /// decoded, is an error rather than a shorter history.
    fn try_load(&self, session_key: &str) -> std::io::Result<Vec<ChatMessage>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare("SELECT role, content FROM sessions WHERE session_key = ?1 ORDER BY id ASC")
            .map_err(std::io::Error::other)?;
        let rows = stmt
            .query_map(params![session_key], |row| {
                Ok(ChatMessage {
                    role: row.get(0)?,
                    content: row.get(1)?,
                })
            })
            .map_err(std::io::Error::other)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(std::io::Error::other)
    }

    fn load_with_timestamps(
        &self,
        session_key: &str,
    ) -> Vec<crate::session_backend::TimestampedMessage> {
        use crate::session_backend::TimestampedMessage;
        let conn = self.conn.lock();
        let mut stmt = match conn.prepare(
            "SELECT role, content, created_at FROM sessions WHERE session_key = ?1 ORDER BY id ASC",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };

        let rows = match stmt.query_map(params![session_key], |row| {
            let role: String = row.get(0)?;
            let content: String = row.get(1)?;
            let created_at_raw: Option<String> = row.get(2).ok();
            let created_at = created_at_raw
                .as_deref()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&Utc));
            Ok(TimestampedMessage {
                message: ChatMessage { role, content },
                created_at,
            })
        }) {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };

        rows.filter_map(|r| r.ok()).collect()
    }

    fn append(&self, session_key: &str, message: &ChatMessage) -> std::io::Result<()> {
        self.append_exchange(session_key, std::slice::from_ref(message))
    }

    /// The row inserts and the metadata update land in one transaction, so a
    /// failure part-way changes nothing: an error after the first insert no
    /// longer leaves a message the metadata does not count, or half of an
    /// exchange, behind.
    ///
    /// The write lock is taken up front (`IMMEDIATE`) so the busy timeout
    /// applies to getting it. A deferred transaction starts from a read
    /// snapshot, and SQLite refuses to turn that into a write at once when
    /// another connection committed in between, without waiting.
    fn append_exchange(&self, session_key: &str, messages: &[ChatMessage]) -> std::io::Result<()> {
        let mut conn = self.conn.lock();
        let now = Utc::now().to_rfc3339();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(std::io::Error::other)?;
        for message in messages {
            Self::append_on(&tx, session_key, message, &now).map_err(std::io::Error::other)?;
        }
        tx.commit().map_err(std::io::Error::other)
    }

    /// `append_exchange` runs in one transaction: a failed statement or
    /// `COMMIT` drops it, and the drop rolls everything back.
    fn append_exchange_is_atomic(&self) -> bool {
        true
    }

    fn append_authorized(
        &self,
        session_key: &str,
        message: &ChatMessage,
        authorize: &crate::session_backend::SessionEffectAuthorization<'_>,
        committed: &mut dyn FnMut(),
    ) -> std::io::Result<usize> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(std::io::Error::other)?;
        // Missing is not an ownerless row: never recreate a deleted session.
        let owner: Option<String> = tx
            .query_row(
                "SELECT principal_id FROM session_metadata WHERE session_key = ?1",
                params![session_key],
                |row| row.get(0),
            )
            .map_err(std::io::Error::other)?;
        let _authority = authorize(owner.as_deref())?;
        Self::append_on(&tx, session_key, message, &Utc::now().to_rfc3339())
            .map_err(std::io::Error::other)?;
        let count: usize = tx
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE session_key = ?1",
                params![session_key],
                |row| row.get(0),
            )
            .map_err(std::io::Error::other)?;
        tx.commit().map_err(std::io::Error::other)?;
        committed();
        Ok(count)
    }

    fn set_session_name_authorized(
        &self,
        session_key: &str,
        name: &str,
        authorize: &crate::session_backend::SessionEffectAuthorization<'_>,
    ) -> std::io::Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(std::io::Error::other)?;
        let owner: Option<String> = tx
            .query_row(
                "SELECT principal_id FROM session_metadata WHERE session_key = ?1",
                params![session_key],
                |row| row.get(0),
            )
            .map_err(std::io::Error::other)?;
        let _authority = authorize(owner.as_deref())?;
        let name_val = if name.is_empty() { None } else { Some(name) };
        tx.execute(
            "UPDATE session_metadata SET name = ?1 WHERE session_key = ?2",
            params![name_val, session_key],
        )
        .map_err(std::io::Error::other)?;
        tx.commit().map_err(std::io::Error::other)
    }

    fn rewrite_messages(&self, session_key: &str, messages: &[ChatMessage]) -> std::io::Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(std::io::Error::other)?;
        Self::rewrite_messages_on(&tx, session_key, messages, None)
            .map_err(std::io::Error::other)?;
        tx.commit().map_err(std::io::Error::other)?;
        Ok(())
    }

    /// Replace the transcript and the breadcrumb flag in one transaction, so
    /// the pair can never commit as a partial write: a crash or error
    /// between the two rolls the whole transaction back rather than leaving
    /// a new transcript paired with a stale flag (or vice versa). The
    /// default `SessionBackend::replace_conversation_state` performs these
    /// as two separate committed operations; this override replaces it for
    /// SQLite where a single transaction can make the pair atomic.
    fn replace_conversation_state(
        &self,
        session_key: &str,
        messages: &[ChatMessage],
        breadcrumb_present: bool,
    ) -> std::io::Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(std::io::Error::other)?;
        Self::rewrite_messages_on(&tx, session_key, messages, Some(breadcrumb_present))
            .map_err(std::io::Error::other)?;
        Self::set_session_trim_breadcrumb_on(&tx, session_key, breadcrumb_present)
            .map_err(std::io::Error::other)?;
        tx.commit().map_err(std::io::Error::other)?;
        Ok(())
    }

    /// One `IMMEDIATE` transaction around the read, the decision and the
    /// write, so a writer on another connection waits for the commit instead
    /// of landing between them.
    fn reconcile_conversation_state(
        &self,
        session_key: &str,
        decide: &mut crate::session_backend::ConversationDecision<'_>,
    ) -> std::io::Result<()> {
        use crate::session_backend::ConversationReconciliation;
        let mut conn = self.conn.lock();
        {
            // A first look in a read transaction: a transcript that needs no
            // correction never waits for the write lock.
            let tx = conn.transaction().map_err(std::io::Error::other)?;
            let messages = Self::load_messages_on(&tx, session_key)?;
            if messages.is_empty() {
                return Ok(());
            }
            let breadcrumb = Self::get_session_trim_breadcrumb_on(&tx, session_key)
                .map_err(std::io::Error::other)?;
            if matches!(
                decide(messages, breadcrumb),
                ConversationReconciliation::Unchanged
            ) {
                return Ok(());
            }
        }
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(std::io::Error::other)?;
        let messages = Self::load_messages_on(&tx, session_key)?;
        if messages.is_empty() {
            // Gone since the first look: say so, and write nothing.
            decide(messages, None);
            return Ok(());
        }
        let breadcrumb = Self::get_session_trim_breadcrumb_on(&tx, session_key)
            .map_err(std::io::Error::other)?;
        match decide(messages, breadcrumb) {
            ConversationReconciliation::Unchanged => return Ok(()),
            ConversationReconciliation::Amend {
                append,
                breadcrumb_present,
            } => {
                if let Some(message) = append {
                    Self::append_on(&tx, session_key, &message, &Utc::now().to_rfc3339())
                        .map_err(std::io::Error::other)?;
                }
                if let Some(present) = breadcrumb_present {
                    Self::set_session_trim_breadcrumb_on(&tx, session_key, present)
                        .map_err(std::io::Error::other)?;
                }
            }
            ConversationReconciliation::Replace {
                messages,
                breadcrumb_present,
            } => {
                Self::rewrite_messages_on(&tx, session_key, &messages, Some(breadcrumb_present))
                    .map_err(std::io::Error::other)?;
                Self::set_session_trim_breadcrumb_on(&tx, session_key, breadcrumb_present)
                    .map_err(std::io::Error::other)?;
            }
        }
        tx.commit().map_err(std::io::Error::other)
    }

    /// Existence-guarded replacement in one transaction: when the metadata
    /// row is gone (a concurrent delete won), return `Ok(false)` without
    /// writing anything, so a completed turn can never recreate a session
    /// the user just deleted. The plain `replace_conversation_state`
    /// breadcrumb upsert would `INSERT` a fresh metadata row here.
    /// `delete_session` holds the same connection mutex, so the existence
    /// probe and both writes are atomic with respect to it. A genuine query
    /// failure (anything other than "no such row") is still an error, not a
    /// silent skip: only a missing row means "deleted".
    fn replace_conversation_state_if_exists(
        &self,
        session_key: &str,
        messages: &[ChatMessage],
        breadcrumb_present: bool,
    ) -> std::io::Result<bool> {
        let mut conn = self.conn.lock();
        // IMMEDIATE: this transaction reads before it writes, and a DEFERRED
        // one can fail with `database is locked` when another connection
        // commits between the read and the write.
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(std::io::Error::other)?;
        let exists = tx
            .query_row(
                "SELECT 1 FROM session_metadata WHERE session_key = ?1 LIMIT 1",
                params![session_key],
                |_| Ok(()),
            )
            .optional()
            .map_err(std::io::Error::other)?
            .is_some();
        if !exists {
            return Ok(false);
        }
        Self::rewrite_messages_on(&tx, session_key, messages, Some(breadcrumb_present))
            .map_err(std::io::Error::other)?;
        Self::set_session_trim_breadcrumb_on(&tx, session_key, breadcrumb_present)
            .map_err(std::io::Error::other)?;
        tx.commit().map_err(std::io::Error::other)?;
        Ok(true)
    }

    fn remove_last(&self, session_key: &str) -> std::io::Result<bool> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(std::io::Error::other)?;

        let last_id: Option<i64> = tx
            .query_row(
                "SELECT id FROM sessions WHERE session_key = ?1 ORDER BY id DESC LIMIT 1",
                params![session_key],
                |row| row.get(0),
            )
            .ok();

        let Some(id) = last_id else {
            return Ok(false);
        };

        // The delete and the count update commit together or not at all.
        tx.execute("DELETE FROM sessions WHERE id = ?1", params![id])
            .map_err(std::io::Error::other)?;
        tx.execute(
            "UPDATE session_metadata SET message_count = MAX(0, message_count - 1)
             WHERE session_key = ?1",
            params![session_key],
        )
        .map_err(std::io::Error::other)?;
        tx.commit().map_err(std::io::Error::other)?;

        Ok(true)
    }

    /// Efficiently update the last message in-place (single UPDATE instead of
    /// DELETE + INSERT). Used for incremental persistence during streaming.
    fn update_last(&self, session_key: &str, message: &ChatMessage) -> std::io::Result<bool> {
        let conn = self.conn.lock();

        let last_id: Option<i64> = conn
            .query_row(
                "SELECT id FROM sessions WHERE session_key = ?1 ORDER BY id DESC LIMIT 1",
                params![session_key],
                |row| row.get(0),
            )
            .ok();

        let Some(id) = last_id else {
            return Ok(false);
        };

        conn.execute(
            "UPDATE sessions SET role = ?1, content = ?2 WHERE id = ?3",
            params![message.role, message.content, id],
        )
        .map_err(std::io::Error::other)?;

        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "UPDATE session_metadata SET last_activity = ?1 WHERE session_key = ?2",
            params![now, session_key],
        )
        .map_err(std::io::Error::other)?;

        Ok(true)
    }

    fn list_sessions(&self) -> Vec<String> {
        let conn = self.conn.lock();
        let mut stmt = match conn
            .prepare("SELECT session_key FROM session_metadata ORDER BY last_activity DESC")
        {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };

        let rows = match stmt.query_map([], |row| row.get(0)) {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };

        rows.filter_map(|r| r.ok()).collect()
    }

    fn list_sessions_with_metadata(&self) -> Vec<SessionMetadata> {
        let conn = self.conn.lock();
        let mut stmt = match conn.prepare(
            "SELECT session_key, created_at, last_activity, message_count, name, agent_alias, channel_id, room_id, sender_id, principal_id, title
             FROM session_metadata ORDER BY last_activity DESC",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };

        let rows = match stmt.query_map([], |row| {
            let key: String = row.get(0)?;
            let created_str: String = row.get(1)?;
            let activity_str: String = row.get(2)?;
            let count: i64 = row.get(3)?;
            let name: Option<String> = row.get(4)?;
            let agent_alias: Option<String> = row.get(5)?;
            let channel_id: Option<String> = row.get(6)?;
            let room_id: Option<String> = row.get(7)?;
            let sender_id: Option<String> = row.get(8)?;
            let principal_id: Option<String> = row.get(9)?;
            let title: Option<String> = row.get(10)?;

            let created = DateTime::parse_from_rfc3339(&created_str)
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            let activity = DateTime::parse_from_rfc3339(&activity_str)
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());

            Ok(SessionMetadata {
                key,
                name,
                title,
                created_at: created,
                last_activity: activity,
                message_count: count as usize,
                agent_alias,
                channel_id,
                room_id,
                sender_id,
                principal_id,
            })
        }) {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };

        rows.filter_map(|r| r.ok()).collect()
    }

    fn cleanup_stale(&self, ttl_hours: u32) -> std::io::Result<usize> {
        let mut conn = self.conn.lock();
        let cutoff = (Utc::now() - Duration::hours(i64::from(ttl_hours))).to_rfc3339();
        // A session and its inbox are one fact: the whole batch commits or
        // none of it does, so a failed delete cannot strand messages whose
        // recipient row is gone.
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(std::io::Error::other)?;

        // Find stale sessions
        let stale_keys: Vec<String> = {
            let mut stmt = tx
                .prepare("SELECT session_key FROM session_metadata WHERE last_activity < ?1")
                .map_err(std::io::Error::other)?;
            let rows = stmt
                .query_map(params![cutoff], |row| row.get(0))
                .map_err(std::io::Error::other)?;
            rows.filter_map(|r| r.ok()).collect()
        };

        let count = stale_keys.len();
        for key in &stale_keys {
            tx.execute("DELETE FROM sessions WHERE session_key = ?1", params![key])
                .map_err(std::io::Error::other)?;
            tx.execute(
                "DELETE FROM session_metadata WHERE session_key = ?1",
                params![key],
            )
            .map_err(std::io::Error::other)?;
            Self::delete_session_inbox_on(&tx, key).map_err(std::io::Error::other)?;
        }
        tx.commit().map_err(std::io::Error::other)?;

        Ok(count)
    }

    fn clear_messages(&self, session_key: &str) -> std::io::Result<usize> {
        let conn = self.conn.lock();

        conn.execute(
            "DELETE FROM sessions WHERE session_key = ?1",
            params![session_key],
        )
        .map_err(std::io::Error::other)?;

        let count = conn.changes() as usize;

        // Reset trim_breadcrumb to NULL (unrecorded) regardless of whether
        // any rows were deleted: a reset transcript has no synthetic marker,
        // and a stale recorded `true` on an already-empty session must not
        // survive to misclassify the next first message. A generated title
        // described the cleared transcript, so it goes too; a name stays.
        conn.execute(
            "UPDATE session_metadata SET message_count = 0, last_activity = ?1, trim_breadcrumb = NULL, title = NULL, transcript_generation = transcript_generation + 1 WHERE session_key = ?2",
            params![Utc::now().to_rfc3339(), session_key],
        )
        .map_err(std::io::Error::other)?;

        Ok(count)
    }

    fn delete_session_key_set(&self, session_keys: &[&str]) -> std::io::Result<bool> {
        let mut conn = self.conn.lock();
        // Reserve the writer before reading metadata. A concurrent adoption
        // can otherwise invalidate the read snapshot before the first DELETE.
        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(std::io::Error::other)?;
        let mut deleted = false;
        for session_key in session_keys {
            let exists: bool = transaction
                .query_row(
                    "SELECT COUNT(*) > 0 FROM session_metadata WHERE session_key = ?1",
                    params![session_key],
                    |row| row.get(0),
                )
                .map_err(std::io::Error::other)?;
            if !exists {
                continue;
            }

            // Delete messages (FTS5 trigger handles sessions_fts cleanup).
            transaction
                .execute(
                    "DELETE FROM sessions WHERE session_key = ?1",
                    params![session_key],
                )
                .map_err(std::io::Error::other)?;

            // This connection cascades attachment deletion atomically. Row
            // binding and open-time reconciliation also protect same-key
            // successors from leftovers created by foreign-key-disabled writers.
            transaction
                .execute(
                    "DELETE FROM session_metadata WHERE session_key = ?1",
                    params![session_key],
                )
                .map_err(std::io::Error::other)?;
            Self::delete_session_inbox_on(&transaction, session_key)
                .map_err(std::io::Error::other)?;
            deleted = true;
        }

        transaction.commit().map_err(std::io::Error::other)?;
        Ok(deleted)
    }

    fn delete_session(&self, session_key: &str) -> std::io::Result<bool> {
        self.delete_session_key_set(&[session_key])
    }

    fn delete_session_key_set_owned(
        &self,
        session_keys: &[&str],
        owner_principal_id: &str,
    ) -> std::io::Result<bool> {
        let mut conn = self.conn.lock();
        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(std::io::Error::other)?;
        let mut owned_keys = Vec::new();
        for session_key in session_keys {
            if owned_keys.contains(session_key) {
                continue;
            }
            let owner: Option<Option<String>> = transaction
                .query_row(
                    "SELECT principal_id FROM session_metadata WHERE session_key = ?1",
                    params![session_key],
                    |row| row.get(0),
                )
                .optional()
                .map_err(std::io::Error::other)?;
            match owner {
                Some(Some(owner)) if owner == owner_principal_id => {
                    owned_keys.push(*session_key);
                }
                Some(_) => return Ok(false),
                None => {}
            }
        }

        for session_key in &owned_keys {
            // Keep the predicate on the deleting statement as well as the
            // transaction-wide preflight. No alias can be deleted if another
            // existing alias belongs to a different principal.
            let deleted = transaction
                .execute(
                    "DELETE FROM session_metadata WHERE session_key = ?1 AND principal_id = ?2",
                    params![session_key, owner_principal_id],
                )
                .map_err(std::io::Error::other)?;
            if deleted != 1 {
                return Err(std::io::Error::other(
                    "owned session key changed during deletion",
                ));
            }
            transaction
                .execute(
                    "DELETE FROM sessions WHERE session_key = ?1",
                    params![session_key],
                )
                .map_err(std::io::Error::other)?;
            Self::delete_session_inbox_on(&transaction, session_key)
                .map_err(std::io::Error::other)?;
        }
        transaction.commit().map_err(std::io::Error::other)?;
        Ok(!owned_keys.is_empty())
    }

    fn with_session_owner(
        &self,
        session_key: &str,
        effect: &mut dyn FnMut(Option<&str>) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let conn = self.conn.lock();
        let owner: Option<String> = conn
            .query_row(
                "SELECT principal_id FROM session_metadata WHERE session_key = ?1",
                params![session_key],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(std::io::Error::other)?
            .flatten();
        effect(owner.as_deref())
    }

    fn delete_session_authorized(
        &self,
        session_key: &str,
        expected_owner: Option<&str>,
        authorize: &crate::session_backend::SessionEffectAuthorization<'_>,
    ) -> std::io::Result<bool> {
        self.delete_session_key_set_authorized(&[session_key], expected_owner, authorize)
    }

    fn delete_session_key_set_authorized(
        &self,
        session_keys: &[&str],
        expected_owner: Option<&str>,
        authorize: &crate::session_backend::SessionEffectAuthorization<'_>,
    ) -> std::io::Result<bool> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(std::io::Error::other)?;
        let mut keys = Vec::new();
        for key in session_keys {
            if keys.contains(key) {
                continue;
            }
            let owner: Option<Option<String>> = tx
                .query_row(
                    "SELECT principal_id FROM session_metadata WHERE session_key = ?1",
                    params![key],
                    |row| row.get(0),
                )
                .optional()
                .map_err(std::io::Error::other)?;
            let Some(owner) = owner else {
                continue;
            };
            if owner.as_deref() != expected_owner {
                return Ok(false);
            }
            keys.push(*key);
        }
        if keys.is_empty() {
            return Ok(false);
        }
        // Every row has the same checked owner. Resolve once under both storage
        // boundaries and retain that hold through commit; reacquiring a fair
        // authority lock per alias could deadlock behind a queued publisher.
        let _authority = authorize(expected_owner)?;
        for key in &keys {
            tx.execute("DELETE FROM sessions WHERE session_key = ?1", params![key])
                .map_err(std::io::Error::other)?;
            let deleted = tx
                .execute(
                    "DELETE FROM session_metadata WHERE session_key = ?1 AND principal_id IS ?2",
                    params![key, expected_owner],
                )
                .map_err(std::io::Error::other)?;
            if deleted != 1 {
                return Err(std::io::Error::other(
                    "authorized session key changed during deletion",
                ));
            }
            Self::delete_session_inbox_on(&tx, key).map_err(std::io::Error::other)?;
        }
        tx.commit().map_err(std::io::Error::other)?;
        Ok(!keys.is_empty())
    }

    fn set_session_state_authorized(
        &self,
        session_key: &str,
        state: &str,
        turn_id: Option<&str>,
        _live_owner: Option<&str>,
        authorize: &crate::session_backend::SessionEffectAuthorization<'_>,
    ) -> std::io::Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(std::io::Error::other)?;
        let owner: Option<String> = tx
            .query_row(
                "SELECT principal_id FROM session_metadata WHERE session_key = ?1",
                params![session_key],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(std::io::Error::other)?
            .flatten();
        let _authority = authorize(owner.as_deref())?;
        let now = Utc::now().to_rfc3339();
        let started_at = (state == "running").then_some(now.as_str());
        tx.execute("UPDATE session_metadata SET state = ?1, turn_id = ?2, turn_started_at = ?3 WHERE session_key = ?4", params![state, turn_id, started_at, session_key]).map_err(std::io::Error::other)?;
        tx.commit().map_err(std::io::Error::other)?;
        Ok(())
    }

    fn delete_session_owned(
        &self,
        session_key: &str,
        owner_principal_id: &str,
    ) -> std::io::Result<bool> {
        let mut conn = self.conn.lock();
        // Transcript, metadata and inbox go together or not at all.
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(std::io::Error::other)?;
        // The predicated metadata delete IS the ownership check: zero rows
        // means not-owned (or missing) and nothing else is touched.
        let owned_rows = tx
            .execute(
                "DELETE FROM session_metadata WHERE session_key = ?1 AND principal_id = ?2",
                params![session_key, owner_principal_id],
            )
            .map_err(std::io::Error::other)?;
        if owned_rows == 0 {
            return Ok(false);
        }
        // Ownership proven and consumed; clean up the message rows (the
        // FTS5 trigger handles sessions_fts).
        tx.execute(
            "DELETE FROM sessions WHERE session_key = ?1",
            params![session_key],
        )
        .map_err(std::io::Error::other)?;
        Self::delete_session_inbox_on(&tx, session_key).map_err(std::io::Error::other)?;
        tx.commit().map_err(std::io::Error::other)?;
        Ok(true)
    }

    #[cfg(feature = "session-messages")]
    fn store_session_message(
        &self,
        message: &zeroclaw_api::session_message::SessionMessage,
    ) -> std::io::Result<()> {
        self.store_session_message_with_authorization(message, None)
    }

    #[cfg(feature = "session-messages")]
    fn store_session_message_authorized(
        &self,
        message: &zeroclaw_api::session_message::SessionMessage,
        authorize: &crate::session_backend::SessionEffectAuthorization<'_>,
    ) -> std::io::Result<()> {
        self.store_session_message_with_authorization(message, Some(authorize))
    }

    #[cfg(feature = "session-messages")]
    fn next_pending_session_message(
        &self,
        target_session_key: &str,
    ) -> std::io::Result<Option<zeroclaw_api::session_message::SessionMessage>> {
        let conn = self.conn.lock();
        // Accepted mail belongs to the recipient. Skip legacy unbound rows and
        // stale recipient bindings so they cannot block later mail. Live policy
        // still belongs to admission.
        let mut pending = conn
            .prepare(
                "SELECT mail.delivery_id, mail.source_session_key, mail.body, mail.accepted_at, \
                 mail.source_agent_alias, mail.target_agent_alias, mail.binding, recipient.created_at, \
                 recipient.agent_alias, recipient.principal_id \
                 FROM session_messages AS mail \
                 JOIN session_metadata AS recipient ON recipient.session_key = mail.target_session_key \
                 WHERE mail.target_session_key = ?1 AND mail.admitted_at IS NULL \
                 AND mail.binding IS NOT NULL ORDER BY mail.id",
            )
            .map_err(std::io::Error::other)?;
        let mut rows = pending
            .query(params![target_session_key])
            .map_err(std::io::Error::other)?;
        while let Some(row) = rows.next().map_err(std::io::Error::other)? {
            let binding_json: String = row.get(6).map_err(std::io::Error::other)?;
            let binding: zeroclaw_api::session_message::SessionMessageBinding =
                serde_json::from_str(&binding_json).map_err(std::io::Error::other)?;
            let recipient_created_at: String = row.get(7).map_err(std::io::Error::other)?;
            let recipient_created_at = DateTime::parse_from_rfc3339(&recipient_created_at)
                .map_err(std::io::Error::other)?;
            let target_alias: Option<String> = row.get(5).map_err(std::io::Error::other)?;
            let recipient_alias: Option<String> = row.get(8).map_err(std::io::Error::other)?;
            let recipient_owner: Option<String> = row.get(9).map_err(std::io::Error::other)?;
            if recipient_created_at != binding.target_created_at
                || target_alias.is_none()
                || target_alias != recipient_alias
                || binding.target_owner != recipient_owner
            {
                continue;
            }
            let accepted_at: String = row.get(3).map_err(std::io::Error::other)?;
            let accepted_at = DateTime::parse_from_rfc3339(&accepted_at)
                .map_err(std::io::Error::other)?
                .with_timezone(&Utc);
            return Ok(Some(zeroclaw_api::session_message::SessionMessage {
                delivery_id: row.get(0).map_err(std::io::Error::other)?,
                source_session_key: row.get(1).map_err(std::io::Error::other)?,
                target_session_key: target_session_key.to_string(),
                body: row.get(2).map_err(std::io::Error::other)?,
                accepted_at,
                source_agent_alias: row.get(4).map_err(std::io::Error::other)?,
                target_agent_alias: target_alias,
                binding: Some(binding),
                admitted: false,
                admitted_at: None,
            }));
        }
        Ok(None)
    }

    #[cfg(feature = "session-messages")]
    fn mark_session_message_admitted(&self, delivery_id: &str) -> std::io::Result<bool> {
        let conn = self.conn.lock();
        let rows = conn
            .execute(
                "UPDATE session_messages SET admitted_at = ?2 \
                 WHERE delivery_id = ?1 AND admitted_at IS NULL",
                params![delivery_id, Utc::now().to_rfc3339()],
            )
            .map_err(std::io::Error::other)?;
        Ok(rows == 1)
    }

    #[cfg(feature = "session-messages")]
    fn mark_session_message_admitted_authorized(
        &self,
        message: &zeroclaw_api::session_message::SessionMessage,
        authorize: &crate::session_backend::SessionEffectAuthorization<'_>,
    ) -> std::io::Result<bool> {
        self.mark_session_message_admitted_with_authorization(message, authorize)
    }

    fn clear_agent_attribution(&self, agent_alias: &str) -> std::io::Result<usize> {
        let conn = self.conn.lock();
        let rows = conn
            .execute(
                "UPDATE session_metadata SET agent_alias = NULL WHERE agent_alias = ?1",
                params![agent_alias],
            )
            .map_err(std::io::Error::other)?;
        Ok(rows)
    }

    fn rename_agent_attribution(&self, from: &str, to: &str) -> std::io::Result<usize> {
        let conn = self.conn.lock();
        let rows = conn
            .execute(
                "UPDATE session_metadata SET agent_alias = ?2 WHERE agent_alias = ?1",
                params![from, to],
            )
            .map_err(std::io::Error::other)?;
        Ok(rows)
    }

    fn count_agent_attribution(&self, agent_alias: &str) -> std::io::Result<usize> {
        // Mirror the `WHERE agent_alias = ?1` predicate `rename_agent_attribution`
        // re-points, so the residue probe matches exactly what a resume moves.
        let conn = self.conn.lock();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM session_metadata WHERE agent_alias = ?1",
                params![agent_alias],
                |row| row.get(0),
            )
            .map_err(std::io::Error::other)?;
        Ok(count.max(0) as usize)
    }

    fn session_exists(&self, session_key: &str) -> bool {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT 1 FROM session_metadata WHERE session_key = ?1 LIMIT 1",
            params![session_key],
            |_| Ok(()),
        )
        .is_ok()
    }

    fn set_session_name(&self, session_key: &str, name: &str) -> std::io::Result<()> {
        let conn = self.conn.lock();
        let name_val = if name.is_empty() { None } else { Some(name) };
        conn.execute(
            "UPDATE session_metadata SET name = ?1 WHERE session_key = ?2",
            params![name_val, session_key],
        )
        .map_err(std::io::Error::other)?;
        Ok(())
    }

    fn get_session_name(&self, session_key: &str) -> std::io::Result<Option<String>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT name FROM session_metadata WHERE session_key = ?1",
            params![session_key],
            |row| row.get(0),
        )
        .map_err(std::io::Error::other)
    }

    fn stores_generated_titles(&self) -> bool {
        true
    }

    fn transcript_token(&self, session_key: &str) -> Option<i64> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT transcript_generation FROM session_metadata WHERE session_key = ?1",
            params![session_key],
            |row| row.get(0),
        )
        .ok()
    }

    fn set_generated_session_title(
        &self,
        session_key: &str,
        title: &str,
        transcript: Option<i64>,
    ) -> std::io::Result<bool> {
        if title.is_empty() {
            return Ok(false);
        }
        let conn = self.conn.lock();
        // One conditional UPDATE: a rename, an earlier title, a delete or a
        // transcript reset that reached the row first leaves it untouched,
        // and a missing row is never created.
        let changed = conn
            .execute(
                "UPDATE session_metadata SET title = ?1
                 WHERE session_key = ?2
                   AND (name IS NULL OR name = '')
                   AND (title IS NULL OR title = '')
                   AND transcript_generation IS ?3",
                params![title, session_key, transcript],
            )
            .map_err(std::io::Error::other)?;
        Ok(changed > 0)
    }

    fn get_session_metadata(&self, session_key: &str) -> Option<SessionMetadata> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT session_key, created_at, last_activity, message_count, name, agent_alias, channel_id, room_id, sender_id, principal_id, title
             FROM session_metadata WHERE session_key = ?1",
            params![session_key],
            |row| {
                let key: String = row.get(0)?;
                let created_str: String = row.get(1)?;
                let activity_str: String = row.get(2)?;
                let count: i64 = row.get(3)?;
                let name: Option<String> = row.get(4)?;
                let agent_alias: Option<String> = row.get(5)?;
                let channel_id: Option<String> = row.get(6)?;
                let room_id: Option<String> = row.get(7)?;
                let sender_id: Option<String> = row.get(8)?;
                let principal_id: Option<String> = row.get(9)?;
                let title: Option<String> = row.get(10)?;

                let created = DateTime::parse_from_rfc3339(&created_str)
                    .map(|dt| dt.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now());
                let activity = DateTime::parse_from_rfc3339(&activity_str)
                    .map(|dt| dt.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now());

                Ok(SessionMetadata {
                    key,
                    name,
                    title,
                    created_at: created,
                    last_activity: activity,
                    message_count: count as usize,
                    agent_alias,
                    channel_id,
                    room_id,
                    sender_id,
                    principal_id,
                })
            },
        )
        .ok()
    }

    fn set_session_state(
        &self,
        session_key: &str,
        state: &str,
        turn_id: Option<&str>,
    ) -> std::io::Result<()> {
        let conn = self.conn.lock();
        let now = Utc::now().to_rfc3339();
        let started_at = if state == "running" {
            Some(now.as_str())
        } else {
            None
        };
        conn.execute(
            "UPDATE session_metadata SET state = ?1, turn_id = ?2, turn_started_at = ?3
             WHERE session_key = ?4",
            params![state, turn_id, started_at, session_key],
        )
        .map_err(std::io::Error::other)?;
        Ok(())
    }

    fn settle_stale_session_state(
        &self,
        session_key: &str,
        observed_turn_id: Option<&str>,
    ) -> std::io::Result<StaleSettlement> {
        let conn = self.conn.lock();
        // The predicate IS the ownership check: a row that now belongs to a
        // newer turn keeps its state and `running` turn id, so settling one
        // turn can never close another that was admitted after the caller's
        // stale check.
        let settled = conn
            .execute(
                "UPDATE session_metadata SET state = 'idle', turn_id = NULL, turn_started_at = NULL
                 WHERE session_key = ?1 AND state = 'running' AND turn_id IS ?2",
                params![session_key, observed_turn_id],
            )
            .map_err(std::io::Error::other)?;
        if settled > 0 {
            return Ok(StaleSettlement::Settled);
        }
        // The row either moved to another turn after the caller read it, or it
        // is no longer `running` at all. Either way this request settled
        // nothing, and answering "aborted" would claim a turn nobody stopped.
        Ok(StaleSettlement::Superseded)
    }

    fn get_session_state(&self, session_key: &str) -> std::io::Result<Option<SessionState>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT state, turn_id, turn_started_at FROM session_metadata WHERE session_key = ?1",
            params![session_key],
            |row| {
                let state: String = row.get(0)?;
                let turn_id: Option<String> = row.get(1)?;
                let started_str: Option<String> = row.get(2)?;
                let turn_started_at = started_str.and_then(|s| {
                    chrono::DateTime::parse_from_rfc3339(&s)
                        .ok()
                        .map(|dt| dt.with_timezone(&Utc))
                });
                Ok(SessionState {
                    state,
                    turn_id,
                    turn_started_at,
                })
            },
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(std::io::Error::other(other)),
        })
    }

    fn list_running_sessions(&self) -> Vec<SessionMetadata> {
        let conn = self.conn.lock();
        let mut stmt = match conn.prepare(
            "SELECT session_key, created_at, last_activity, message_count, name, agent_alias, channel_id, room_id, sender_id, principal_id, title
             FROM session_metadata WHERE state = 'running' ORDER BY turn_started_at DESC",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };

        let rows = match stmt.query_map([], |row| {
            let key: String = row.get(0)?;
            let created_str: String = row.get(1)?;
            let activity_str: String = row.get(2)?;
            let count: i64 = row.get(3)?;
            let name: Option<String> = row.get(4)?;
            let agent_alias: Option<String> = row.get(5)?;
            let channel_id: Option<String> = row.get(6)?;
            let room_id: Option<String> = row.get(7)?;
            let sender_id: Option<String> = row.get(8)?;
            let principal_id: Option<String> = row.get(9)?;
            let title: Option<String> = row.get(10)?;
            let created = DateTime::parse_from_rfc3339(&created_str)
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            let activity = DateTime::parse_from_rfc3339(&activity_str)
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            Ok(SessionMetadata {
                key,
                name,
                title,
                created_at: created,
                last_activity: activity,
                message_count: count as usize,
                agent_alias,
                channel_id,
                room_id,
                sender_id,
                principal_id,
            })
        }) {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };

        rows.filter_map(|r| r.ok()).collect()
    }

    fn list_stuck_sessions(&self, threshold_secs: u64) -> Vec<SessionMetadata> {
        let conn = self.conn.lock();
        let cutoff = (Utc::now() - chrono::Duration::seconds(threshold_secs as i64)).to_rfc3339();
        let mut stmt = match conn.prepare(
            "SELECT session_key, created_at, last_activity, message_count, name, agent_alias, channel_id, room_id, sender_id, principal_id, title
             FROM session_metadata
             WHERE state = 'running' AND turn_started_at < ?1
             ORDER BY turn_started_at ASC",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };

        let rows = match stmt.query_map(params![cutoff], |row| {
            let key: String = row.get(0)?;
            let created_str: String = row.get(1)?;
            let activity_str: String = row.get(2)?;
            let count: i64 = row.get(3)?;
            let name: Option<String> = row.get(4)?;
            let agent_alias: Option<String> = row.get(5)?;
            let channel_id: Option<String> = row.get(6)?;
            let room_id: Option<String> = row.get(7)?;
            let sender_id: Option<String> = row.get(8)?;
            let principal_id: Option<String> = row.get(9)?;
            let title: Option<String> = row.get(10)?;
            let created = DateTime::parse_from_rfc3339(&created_str)
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            let activity = DateTime::parse_from_rfc3339(&activity_str)
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            Ok(SessionMetadata {
                key,
                name,
                title,
                created_at: created,
                last_activity: activity,
                message_count: count as usize,
                agent_alias,
                channel_id,
                room_id,
                sender_id,
                principal_id,
            })
        }) {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };

        rows.filter_map(|r| r.ok()).collect()
    }

    fn search(&self, query: &SessionQuery) -> Vec<SessionMetadata> {
        let Some(keyword) = &query.keyword else {
            return self.list_sessions_with_metadata();
        };

        let conn = self.conn.lock();
        let limit = query.limit.unwrap_or(50) as i64;

        // FTS5 search
        let mut stmt = match conn.prepare(
            "SELECT DISTINCT f.session_key
             FROM sessions_fts f
             WHERE sessions_fts MATCH ?1
             LIMIT ?2",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };

        // Quote each word for FTS5
        let fts_query: String = keyword
            .split_whitespace()
            .map(|w| format!("\"{w}\""))
            .collect::<Vec<_>>()
            .join(" OR ");

        let keys: Vec<String> = match stmt.query_map(params![fts_query, limit], |row| row.get(0)) {
            Ok(r) => r.filter_map(|r| r.ok()).collect(),
            Err(_) => return Vec::new(),
        };

        // Look up metadata for matched sessions
        keys.iter()
            .filter_map(|key| {
                conn.query_row(
                    "SELECT created_at, last_activity, message_count, name, agent_alias, channel_id, room_id, sender_id, principal_id, title FROM session_metadata WHERE session_key = ?1",
                    params![key],
                    |row| {
                        let created_str: String = row.get(0)?;
                        let activity_str: String = row.get(1)?;
                        let count: i64 = row.get(2)?;
                        let name: Option<String> = row.get(3)?;
                        let agent_alias: Option<String> = row.get(4)?;
                        let channel_id: Option<String> = row.get(5)?;
                        let room_id: Option<String> = row.get(6)?;
                        let sender_id: Option<String> = row.get(7)?;
                        let principal_id: Option<String> = row.get(8)?;
                        let title: Option<String> = row.get(9)?;
                        Ok(SessionMetadata {
                            key: key.clone(),
                            name,
                            title,
                            created_at: DateTime::parse_from_rfc3339(&created_str)
                                .map(|dt| dt.with_timezone(&Utc))
                                .unwrap_or_else(|_| Utc::now()),
                            last_activity: DateTime::parse_from_rfc3339(&activity_str)
                                .map(|dt| dt.with_timezone(&Utc))
                                .unwrap_or_else(|_| Utc::now()),
                            message_count: count as usize,
                            agent_alias,
                            channel_id,
                            room_id,
                            sender_id,
                            principal_id,
                        })
                    },
                )
                .ok()
            })
            .collect()
    }

    fn search_messages(
        &self,
        query: &SessionMessageQuery,
    ) -> std::io::Result<Vec<SessionMessageHit>> {
        let terms = session_search_terms(&query.query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let limit = query
            .limit
            .clamp(SESSION_SEARCH_MIN_LIMIT, SESSION_SEARCH_MAX_LIMIT) as i64;
        let conn = self.conn.lock();
        sqlite_fts_search_messages(&conn, query, &terms, limit).or_else(|fts_error| {
            sqlite_like_search_messages(&conn, query, &terms, limit).map_err(|like_error| {
                std::io::Error::other(format!(
                    "session message search failed (FTS: {fts_error}; LIKE fallback: {like_error})"
                ))
            })
        })
    }

    fn set_session_agent_alias(&self, session_key: &str, agent_alias: &str) -> std::io::Result<()> {
        let conn = self.conn.lock();
        let alias_val = if agent_alias.is_empty() {
            None
        } else {
            Some(agent_alias)
        };
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO session_metadata (session_key, created_at, last_activity, message_count, agent_alias)
             VALUES (?1, ?2, ?3, 0, ?4)
             ON CONFLICT(session_key) DO UPDATE SET agent_alias = excluded.agent_alias",
            params![session_key, now, now, alias_val],
        )
        .map_err(std::io::Error::other)?;
        Ok(())
    }

    fn set_session_principal(&self, session_key: &str, principal_id: &str) -> std::io::Result<()> {
        let conn = self.conn.lock();
        let principal_val = if principal_id.is_empty() {
            None
        } else {
            Some(principal_id)
        };
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO session_metadata (session_key, created_at, last_activity, message_count, principal_id)
             VALUES (?1, ?2, ?3, 0, ?4)
             ON CONFLICT(session_key) DO UPDATE SET principal_id = excluded.principal_id",
            params![session_key, now, now, principal_val],
        )
        .map_err(std::io::Error::other)?;
        Ok(())
    }

    fn get_session_agent_alias(&self, session_key: &str) -> std::io::Result<Option<String>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT agent_alias FROM session_metadata WHERE session_key = ?1",
            params![session_key],
            |row| row.get(0),
        )
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(std::io::Error::other(other)),
        })
    }

    fn set_session_trim_breadcrumb(&self, session_key: &str, present: bool) -> std::io::Result<()> {
        let conn = self.conn.lock();
        Self::set_session_trim_breadcrumb_on(&conn, session_key, present)
            .map_err(std::io::Error::other)
    }

    fn get_session_trim_breadcrumb(&self, session_key: &str) -> std::io::Result<Option<bool>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT trim_breadcrumb FROM session_metadata WHERE session_key = ?1",
            params![session_key],
            |row| row.get::<_, Option<i64>>(0),
        )
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(std::io::Error::other(other)),
        })
        .map(|v| v.map(|n| n != 0))
    }

    fn claim_session_agent_alias(
        &self,
        session_key: &str,
        agent_alias: &str,
    ) -> std::io::Result<crate::session_backend::ClaimOutcome> {
        use crate::session_backend::ClaimOutcome;
        // Hold the single connection lock across read + conditional write so
        // the compare-and-set is atomic against concurrent claims.
        let conn = self.conn.lock();
        let existing: Option<String> = conn
            .query_row(
                "SELECT agent_alias FROM session_metadata WHERE session_key = ?1",
                params![session_key],
                |row| row.get(0),
            )
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(std::io::Error::other(other)),
            })?;
        match existing {
            Some(ref owner) if owner != agent_alias => Ok(ClaimOutcome::Conflict(owner.clone())),
            Some(_) => Ok(ClaimOutcome::Claimed),
            None => {
                // The session has no recorded owner, so claiming it needs a
                // write. Take the database write lock so the history probe and
                // the conditional owner write share one atomic unit with any
                // concurrent append / delete on an independent connection.
                // Without it, an append that lands between the probe and the
                // fresh `INSERT` leaves the transcript in place while the
                // `INSERT` still succeeds, so the claimant would read another
                // party's history as its own. (`busy_timeout` set at open makes
                // this wait through a competing writer.)
                conn.execute_batch("BEGIN IMMEDIATE")
                    .map_err(std::io::Error::other)?;
                // Decide everything inside one closure so any error rolls back
                // the transaction instead of leaving it dangling on the
                // connection (a later BEGIN would then fail as nested).
                let outcome: std::io::Result<ClaimOutcome> = (|| {
                    // Re-probe the owner under the write lock; a concurrent
                    // claimant may have won between the outer read and the
                    // lock. COALESCE normalizes the NULL ownerless cell so
                    // reading it never surfaces an InvalidColumnType error.
                    let owner_now: Option<String> = conn
                        .query_row(
                            "SELECT COALESCE(agent_alias, '')
                             FROM session_metadata WHERE session_key = ?1",
                            params![session_key],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(std::io::Error::other)?;
                    match owner_now {
                        Some(owner) if !owner.is_empty() && owner != agent_alias => {
                            Ok(ClaimOutcome::Conflict(owner))
                        }
                        Some(owner) if owner == agent_alias => Ok(ClaimOutcome::Claimed),
                        _ => {
                            // Still unowned. If the session already carries
                            // transcript history, ordinary claim MUST NOT adopt
                            // it — the first claimant would silently read
                            // another agent's history. Return `NeedsMigration`
                            // so the handler refuses to load and the trusted
                            // migration CLI can adopt via
                            // `adopt_session_agent_alias` after operator
                            // preflight.
                            let has_history: bool = conn
                                .query_row(
                                    "SELECT EXISTS(SELECT 1 FROM sessions WHERE session_key = ?1)",
                                    params![session_key],
                                    |row| row.get::<_, i64>(0).map(|n| n != 0),
                                )
                                .map_err(std::io::Error::other)?;
                            if has_history {
                                return Ok(ClaimOutcome::NeedsMigration);
                            }
                            // Test-only: hold the claim here, after the probe
                            // and before the owner write, so a regression test
                            // can prove a concurrent writer is fenced out by
                            // the open `BEGIN IMMEDIATE` transaction.
                            #[cfg(test)]
                            claim_gate::pause(session_key);
                            // Empty new session. Insert the row if missing, and
                            // set the owner only when the row is still
                            // ownerless. The `WHERE` clause applies to the
                            // `ON CONFLICT DO UPDATE` branch alone, so it
                            // re-checks the ownerless-and-no-transcript
                            // preconditions for an existing metadata row in the
                            // same statement the owner is written.
                            let now = Utc::now().to_rfc3339();
                            let affected = conn
                                .execute(
                                    "INSERT INTO session_metadata (session_key, created_at, last_activity, message_count, agent_alias)
                                     VALUES (?1, ?2, ?3, 0, ?4)
                                     ON CONFLICT(session_key) DO UPDATE SET agent_alias = excluded.agent_alias
                                     WHERE session_metadata.agent_alias IS NULL
                                       AND NOT EXISTS (SELECT 1 FROM sessions WHERE session_key = excluded.session_key)",
                                    params![session_key, now, now, agent_alias],
                                )
                                .map_err(std::io::Error::other)?;
                            if affected == 0 {
                                // Defensive: the guarded write was skipped even
                                // under the write lock. Re-read to report the
                                // precondition that broke rather than claiming a
                                // session whose state we did not write.
                                let state: Option<(String, bool)> = conn
                                    .query_row(
                                        "SELECT COALESCE(agent_alias, ''),
                                                EXISTS(SELECT 1 FROM sessions WHERE session_key = ?1)
                                         FROM session_metadata WHERE session_key = ?1",
                                        params![session_key],
                                        |row| Ok((row.get(0)?, row.get(1)?)),
                                    )
                                    .optional()
                                    .map_err(std::io::Error::other)?;
                                match state {
                                    Some((owner, _)) if !owner.is_empty() => {
                                        Ok(ClaimOutcome::Conflict(owner))
                                    }
                                    Some((_, true)) => Ok(ClaimOutcome::NeedsMigration),
                                    // Ownerless and empty (or the metadata row
                                    // was deleted): nothing to attach, treat as
                                    // claimed.
                                    Some((_, false)) | None => Ok(ClaimOutcome::Claimed),
                                }
                            } else {
                                Ok(ClaimOutcome::Claimed)
                            }
                        }
                    }
                })();
                // Close the transaction on every path without `?`: returning
                // early here would leave it open on this shared connection, and
                // the next writer would fail with "cannot start a transaction
                // within a transaction".
                let closing = match &outcome {
                    Ok(ClaimOutcome::Claimed) => conn.execute_batch("COMMIT"),
                    Ok(ClaimOutcome::Conflict(_)) | Ok(ClaimOutcome::NeedsMigration) | Err(_) => {
                        conn.execute_batch("ROLLBACK")
                    }
                };
                if let Err(e) = closing {
                    // A failed COMMIT leaves the claim unapplied. Unwind so the
                    // connection is not left inside a transaction, then report
                    // the failure rather than a half-applied claim.
                    let _ = conn.execute_batch("ROLLBACK");
                    return Err(std::io::Error::other(e));
                }
                outcome
            }
        }
    }

    fn adopt_session_agent_alias(
        &self,
        session_key: &str,
        agent_alias: &str,
    ) -> std::io::Result<crate::session_backend::AdoptOutcome> {
        use crate::session_backend::AdoptOutcome;
        // Single connection-lock acquisition across read + conditional write.
        // This is a std (non-reentrant) Mutex, so every read below uses raw
        // SQL — never `session_exists` / `load` / `get_session_agent_alias`
        // / `claim_session_agent_alias`, any of which would re-lock and
        // deadlock.
        let conn = self.conn.lock();
        let existing: Option<String> = conn
            .query_row(
                "SELECT agent_alias FROM session_metadata WHERE session_key = ?1",
                params![session_key],
                |row| row.get(0),
            )
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(std::io::Error::other(other)),
            })?;
        match existing {
            Some(ref owner) if owner != agent_alias => Ok(AdoptOutcome::Conflict(owner.clone())),
            Some(_) => Ok(AdoptOutcome::Adopted),
            None => {
                // The session has no recorded owner, so attaching one needs a
                // write. Take the database write lock so the presence check and
                // the conditional write share one atomic unit with any
                // concurrent append / delete on an independent connection —
                // closing the adoption-vs-delete TOCTOU. (`busy_timeout` set at
                // open makes this wait through a competing writer.)
                conn.execute_batch("BEGIN IMMEDIATE")
                    .map_err(std::io::Error::other)?;
                // Decide everything inside one closure so any error rolls back
                // the transaction instead of leaving it dangling on the
                // connection (a later BEGIN would then fail as nested).
                let outcome: std::io::Result<AdoptOutcome> = (|| {
                    // Re-probe the owner under the write lock; a concurrent
                    // adopter may have won between the outer read and the lock.
                    // COALESCE normalizes the NULL ownerless cell so reading it
                    // never surfaces an InvalidColumnType error.
                    let owner_now: Option<String> = conn
                        .query_row(
                            "SELECT COALESCE(agent_alias, '')
                             FROM session_metadata WHERE session_key = ?1",
                            params![session_key],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(std::io::Error::other)?;
                    match owner_now {
                        Some(owner) if !owner.is_empty() && owner != agent_alias => {
                            Ok(AdoptOutcome::Conflict(owner))
                        }
                        Some(owner) if owner == agent_alias => Ok(AdoptOutcome::Adopted),
                        _ => {
                            // Still unowned: decide from what actually exists.
                            let has_meta: i64 = conn
                                .query_row(
                                    "SELECT COUNT(1) FROM session_metadata WHERE session_key = ?1",
                                    params![session_key],
                                    |row| row.get(0),
                                )
                                .map_err(std::io::Error::other)?;
                            let has_sess: i64 = conn
                                .query_row(
                                    "SELECT COUNT(1) FROM sessions WHERE session_key = ?1",
                                    params![session_key],
                                    |row| row.get(0),
                                )
                                .map_err(std::io::Error::other)?;
                            if has_meta == 0 && has_sess == 0 {
                                // Deleted concurrently: never ghost a metadata row.
                                Ok(AdoptOutcome::Missing)
                            } else if has_meta > 0 {
                                // Ownerless metadata row: attach the owner in place.
                                let now = Utc::now().to_rfc3339();
                                conn.execute(
                                    "UPDATE session_metadata
                                        SET agent_alias = ?2, last_activity = ?3
                                      WHERE session_key = ?1 AND agent_alias IS NULL",
                                    params![session_key, agent_alias, now],
                                )
                                .map_err(std::io::Error::other)?;
                                Ok(AdoptOutcome::Adopted)
                            } else {
                                // Transcript present but metadata row missing:
                                // backfill it, then attach the owner.
                                let now = Utc::now().to_rfc3339();
                                conn.execute(
                                    "INSERT INTO session_metadata
                                         (session_key, created_at, last_activity, message_count, agent_alias)
                                     VALUES (?1, ?2, ?3,
                                             (SELECT COUNT(*) FROM sessions WHERE session_key = ?1),
                                             ?4)",
                                    params![session_key, now, now, agent_alias],
                                )
                                .map_err(std::io::Error::other)?;
                                Ok(AdoptOutcome::Adopted)
                            }
                        }
                    }
                })();
                // Close the transaction on every path without `?`: returning
                // early here would leave it open on this shared connection, and
                // the next writer — including a later adoption — would fail with
                // "cannot start a transaction within a transaction".
                let closing = match &outcome {
                    Ok(AdoptOutcome::Adopted) => conn.execute_batch("COMMIT"),
                    Ok(AdoptOutcome::Conflict(_)) | Ok(AdoptOutcome::Missing) | Err(_) => {
                        conn.execute_batch("ROLLBACK")
                    }
                };
                if let Err(e) = closing {
                    // A failed COMMIT leaves the adoption unapplied. Unwind so
                    // the connection is not left inside a transaction, then
                    // report the failure rather than a half-applied adoption.
                    let _ = conn.execute_batch("ROLLBACK");
                    return Err(std::io::Error::other(e));
                }
                outcome
            }
        }
    }

    fn unclaim_if_ownerless_and_empty(
        &self,
        session_key: &str,
        agent_alias: &str,
    ) -> std::io::Result<bool> {
        // Rolls back a claim left as an owner-only ghost row when the caller
        // failed to install the live session. Deletes only a row still owned
        // by `agent_alias`, still empty, and backed by no transcript — it can
        // never remove another owner or a session with real content.
        let conn = self.conn.lock();
        let affected = conn
            .execute(
                "DELETE FROM session_metadata
                  WHERE session_key = ?1 AND agent_alias = ?2
                    AND message_count = 0
                    AND NOT EXISTS (SELECT 1 FROM sessions WHERE session_key = ?1)",
                params![session_key, agent_alias],
            )
            .map_err(std::io::Error::other)?;
        Ok(affected > 0)
    }

    fn supports_atomic_claim(&self) -> bool {
        // The claim_session_agent_alias override above holds the
        // single connection lock across read + conditional write
        // so a concurrent caller cannot observe a stale "no owner"
        // state and overwrite the winner. This is the only backend
        // in tree that does so; JSONL returns the default
        // `Err(Unsupported)` and stays at `false` to keep
        // callers from picking the unsafe `get + set` path.
        true
    }

    fn set_session_context(
        &self,
        session_key: &str,
        context: SessionContext<'_>,
    ) -> std::io::Result<()> {
        let conn = self.conn.lock();
        fn normalize(v: Option<&str>) -> Option<&str> {
            v.map(str::trim).filter(|s| !s.is_empty())
        }
        let channel_id = normalize(context.channel_id);
        let room_id = normalize(context.room_id);
        let sender_id = normalize(context.sender_id);
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO session_metadata
                (session_key, created_at, last_activity, message_count, channel_id, room_id, sender_id)
             VALUES (?1, ?2, ?3, 0, ?4, ?5, ?6)
             ON CONFLICT(session_key) DO UPDATE SET
                channel_id = COALESCE(excluded.channel_id, session_metadata.channel_id),
                room_id    = COALESCE(excluded.room_id,    session_metadata.room_id),
                sender_id  = COALESCE(excluded.sender_id,  session_metadata.sender_id)",
            params![session_key, now, now, channel_id, room_id, sender_id],
        )
        .map_err(std::io::Error::other)?;
        Ok(())
    }
}

/// Bound on the transcript rows the LIKE fallback scan examines.
const SESSION_SEARCH_LIKE_SCAN_LIMIT: i64 = 10_000;
/// Longest snippet a search hit carries, in characters.
const SESSION_SEARCH_SNIPPET_CHARS: usize = 300;

fn session_search_terms(query: &str) -> Vec<String> {
    query.split_whitespace().map(str::to_string).collect()
}

fn session_search_fts_expression(terms: &[String]) -> String {
    terms
        .iter()
        .map(|term| format!("content:\"{}\"", term.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" OR ")
}

fn session_search_like_pattern(term: &str) -> String {
    let mut pattern = String::with_capacity(term.len() + 2);
    pattern.push('%');
    for ch in term.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    pattern.push('%');
    pattern
}

fn session_search_truncate(text: &str) -> String {
    text.chars().take(SESSION_SEARCH_SNIPPET_CHARS).collect()
}

fn session_search_snippet_around(content: &str, terms: &[String]) -> String {
    let lower = content.to_ascii_lowercase();
    let offset = terms
        .iter()
        .filter_map(|term| lower.find(&term.to_ascii_lowercase()))
        .min()
        .unwrap_or(0);
    let match_char = content
        .char_indices()
        .take_while(|(index, _)| *index < offset)
        .count();
    let start_char = match_char.saturating_sub(60);
    content
        .chars()
        .skip(start_char)
        .take(SESSION_SEARCH_SNIPPET_CHARS)
        .collect()
}

fn parse_search_created_at(index: usize, created_at: &str) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(created_at)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                index,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
}

fn push_search_filter(sql: &mut String, values: &mut Vec<Value>, clause: &str, value: &str) {
    values.push(Value::Text(value.to_string()));
    sql.push_str(&format!(" AND {clause} ?{}", values.len()));
}

fn push_search_role_filter(sql: &mut String, values: &mut Vec<Value>, roles: &[String]) {
    if roles.is_empty() {
        return;
    }
    let mut placeholders = Vec::with_capacity(roles.len());
    for role in roles {
        values.push(Value::Text(role.clone()));
        placeholders.push(format!("?{}", values.len()));
    }
    sql.push_str(&format!(" AND s.role IN ({})", placeholders.join(", ")));
}

fn sqlite_fts_search_messages(
    conn: &Connection,
    query: &SessionMessageQuery,
    terms: &[String],
    limit: i64,
) -> rusqlite::Result<Vec<SessionMessageHit>> {
    let mut sql = String::from(
        "SELECT s.session_key, s.id, s.role, s.created_at, \
                snippet(sessions_fts, 1, '', '', '...', 32) \
         FROM sessions_fts \
         JOIN sessions s ON s.id = sessions_fts.rowid \
         JOIN session_metadata m ON m.session_key = s.session_key \
         WHERE sessions_fts MATCH ?1",
    );
    let mut values = vec![Value::Text(session_search_fts_expression(terms))];
    if let Some(session_key) = query.session_key.as_deref() {
        push_search_filter(&mut sql, &mut values, "s.session_key =", session_key);
    }
    if let Some(agent_alias) = query.agent_alias.as_deref() {
        push_search_filter(&mut sql, &mut values, "m.agent_alias =", agent_alias);
    }
    push_search_role_filter(&mut sql, &mut values, &query.roles);
    values.push(Value::Integer(limit));
    sql.push_str(&format!(
        " ORDER BY s.created_at DESC, s.id DESC LIMIT ?{}",
        values.len()
    ));

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(values.iter()), |row| {
        let created_at: String = row.get(3)?;
        let snippet: Option<String> = row.get(4)?;
        Ok(SessionMessageHit {
            session_key: row.get(0)?,
            message_id: row.get(1)?,
            role: row.get(2)?,
            created_at: parse_search_created_at(3, &created_at)?,
            snippet: session_search_truncate(snippet.as_deref().unwrap_or_default()),
        })
    })?;
    rows.collect()
}

fn sqlite_like_search_messages(
    conn: &Connection,
    query: &SessionMessageQuery,
    terms: &[String],
    limit: i64,
) -> rusqlite::Result<Vec<SessionMessageHit>> {
    let mut sql = String::from(
        "SELECT s.session_key, s.id, s.role, s.created_at, s.content \
         FROM ( \
             SELECT id, session_key, role, content, created_at \
             FROM sessions \
             ORDER BY created_at DESC, id DESC \
             LIMIT ?1 \
         ) s \
         JOIN session_metadata m ON m.session_key = s.session_key \
         WHERE (",
    );
    let mut values = vec![Value::Integer(SESSION_SEARCH_LIKE_SCAN_LIMIT)];
    for (index, term) in terms.iter().enumerate() {
        if index > 0 {
            sql.push_str(" OR ");
        }
        values.push(Value::Text(session_search_like_pattern(term)));
        sql.push_str(&format!("s.content LIKE ?{} ESCAPE '\\'", values.len()));
    }
    sql.push(')');
    if let Some(session_key) = query.session_key.as_deref() {
        push_search_filter(&mut sql, &mut values, "s.session_key =", session_key);
    }
    if let Some(agent_alias) = query.agent_alias.as_deref() {
        push_search_filter(&mut sql, &mut values, "m.agent_alias =", agent_alias);
    }
    push_search_role_filter(&mut sql, &mut values, &query.roles);
    values.push(Value::Integer(limit));
    sql.push_str(&format!(
        " ORDER BY s.created_at DESC, s.id DESC LIMIT ?{}",
        values.len()
    ));

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(values.iter()), |row| {
        let created_at: String = row.get(3)?;
        let content: String = row.get(4)?;
        Ok(SessionMessageHit {
            session_key: row.get(0)?,
            message_id: row.get(1)?,
            role: row.get(2)?,
            created_at: parse_search_created_at(3, &created_at)?,
            snippet: session_search_snippet_around(&content, terms),
        })
    })?;
    rows.collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn linked_sqlite_meets_wal_security_floor() {
        // RUSTSEC-2026-0459 affects SQLite before 3.54.0. Check the linked
        // library rather than only the manifest or Cargo.lock version.
        assert!(
            rusqlite::version_number() >= 3_054_000,
            "linked SQLite {} is affected by RUSTSEC-2026-0459",
            rusqlite::version()
        );
    }

    #[test]
    fn guarded_state_and_delete_recheck_owner_and_authority_after_connection_wait() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        for delete in [false, true] {
            let tmp = tempfile::TempDir::new().unwrap();
            let backend = Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
            backend.set_session_agent_alias("s", "test").unwrap();
            backend.set_session_principal("s", "user:bob").unwrap();
            backend.append("s", &ChatMessage::user("private")).unwrap();
            let before = backend.get_session_state("s").unwrap();
            let allowed = Arc::new(AtomicBool::new(true));
            let lock = backend.conn.lock();
            let (started, waiting) = std::sync::mpsc::channel();
            let worker_backend = Arc::clone(&backend);
            let worker_allowed = Arc::clone(&allowed);
            let worker = std::thread::spawn(move || {
                started.send(()).unwrap();
                let authorize = |owner: Option<&str>| -> std::io::Result<
                    Box<dyn crate::session_backend::SessionEffectGuard>,
                > {
                    assert_eq!(owner, Some("user:bob"));
                    if !worker_allowed.load(Ordering::SeqCst) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "revoked",
                        ));
                    }
                    Ok(Box::new(()))
                };
                if delete {
                    worker_backend
                        .delete_session_authorized("s", Some("user:bob"), &authorize)
                        .map(|_| ())
                } else {
                    worker_backend.set_session_state_authorized(
                        "s",
                        "running",
                        Some("turn"),
                        Some("user:alice"),
                        &authorize,
                    )
                }
            });
            waiting.recv().unwrap();
            allowed.store(false, Ordering::SeqCst);
            drop(lock);
            assert!(worker.join().unwrap().is_err());
            assert_eq!(
                backend.get_session_state("s").unwrap().map(|s| (
                    s.state,
                    s.turn_id,
                    s.turn_started_at
                )),
                before.map(|s| (s.state, s.turn_id, s.turn_started_at))
            );
            assert_eq!(backend.load("s").len(), 1);
            assert_eq!(
                backend
                    .get_session_metadata("s")
                    .unwrap()
                    .principal_id
                    .as_deref(),
                Some("user:bob")
            );
        }
    }

    use super::*;
    use crate::session_prompts::MAX_SESSION_PROMPT_BYTES;
    use crate::session_store::SessionStore;
    use std::sync::{Arc, Barrier, mpsc};
    use std::time::Duration as StdDuration;
    use tempfile::TempDir;

    #[cfg(feature = "session-messages")]
    fn peer_message(
        backend: &SqliteSessionBackend,
        id: &str,
        target: &str,
        body: &str,
    ) -> zeroclaw_api::session_message::SessionMessage {
        backend
            .set_session_agent_alias("source_session", "agent")
            .unwrap();
        if backend.session_exists(target) {
            backend.set_session_agent_alias(target, "agent").unwrap();
        }
        let source = backend.get_session_metadata("source_session").unwrap();
        let target_metadata = backend.get_session_metadata(target);
        zeroclaw_api::session_message::SessionMessage::new(
            id,
            "source_session",
            target,
            body,
            Some("agent".into()),
            Some("agent".into()),
        )
        .with_binding(zeroclaw_api::session_message::SessionMessageBinding {
            source_owner: source.principal_id,
            target_owner: target_metadata
                .as_ref()
                .and_then(|m| m.principal_id.clone()),
            source_created_at: source.created_at,
            target_created_at: target_metadata.map_or_else(Utc::now, |m| m.created_at),
        })
    }

    #[test]
    #[cfg(feature = "session-messages")]
    fn session_messages_are_pending_in_order_until_admitted() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("target", &ChatMessage::user("hi")).unwrap();
        backend.append("other", &ChatMessage::user("hi")).unwrap();
        backend
            .store_session_message(&peer_message(&backend, "d1", "target", "first"))
            .unwrap();
        backend
            .store_session_message(&peer_message(&backend, "d2", "target", "second"))
            .unwrap();
        backend
            .store_session_message(&peer_message(&backend, "d3", "other", "elsewhere"))
            .unwrap();

        let next = backend
            .next_pending_session_message("target")
            .unwrap()
            .unwrap();
        assert_eq!(
            (next.delivery_id.as_str(), next.body.as_str()),
            ("d1", "first")
        );
        assert_eq!(next.source_session_key, "source_session");
        assert!(!next.admitted);
        // Reading does not admit.
        assert_eq!(
            backend
                .next_pending_session_message("target")
                .unwrap()
                .unwrap()
                .delivery_id,
            "d1"
        );

        assert!(backend.mark_session_message_admitted("d1").unwrap());
        assert!(
            !backend.mark_session_message_admitted("d1").unwrap(),
            "admitted once"
        );
        assert_eq!(
            backend
                .next_pending_session_message("target")
                .unwrap()
                .unwrap()
                .delivery_id,
            "d2"
        );
        assert!(backend.mark_session_message_admitted("d2").unwrap());
        assert!(
            backend
                .next_pending_session_message("target")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            backend
                .next_pending_session_message("other")
                .unwrap()
                .unwrap()
                .delivery_id,
            "d3"
        );
    }

    #[test]
    #[cfg(feature = "session-messages")]
    fn stale_recipient_mail_does_not_block_messages_after_agent_rename() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("target", &ChatMessage::user("hi")).unwrap();
        backend
            .set_session_principal("source_session", "user:alice")
            .unwrap();
        backend
            .set_session_principal("target", "user:alice")
            .unwrap();
        let stale = peer_message(&backend, "old", "target", "before rename");
        backend.store_session_message(&stale).unwrap();

        assert_eq!(
            backend
                .rename_agent_attribution("agent", "renamed")
                .unwrap(),
            2
        );
        assert!(
            backend
                .next_pending_session_message("target")
                .unwrap()
                .is_none()
        );

        let fresh = zeroclaw_api::session_message::SessionMessage::new(
            "new",
            "source_session",
            "target",
            "after rename",
            Some("renamed".into()),
            Some("renamed".into()),
        )
        .with_binding(stale.binding.clone().unwrap());
        backend.store_session_message(&fresh).unwrap();
        let pending = backend
            .next_pending_session_message("target")
            .unwrap()
            .unwrap();
        assert_eq!(pending, fresh);
        assert!(
            backend
                .mark_session_message_admitted_authorized(&pending, &|owner| {
                    assert_eq!(owner, Some("user:alice"));
                    Ok(Box::new(()))
                })
                .unwrap()
        );
        assert!(
            backend
                .next_pending_session_message("target")
                .unwrap()
                .is_none()
        );
        assert!(
            backend
                .conn
                .lock()
                .query_row(
                    "SELECT admitted_at IS NULL FROM session_messages WHERE delivery_id = 'old'",
                    [],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap()
        );
    }

    #[test]
    #[cfg(feature = "session-messages")]
    fn session_messages_survive_reopen_and_duplicate_delivery_ids_are_rejected() {
        let tmp = TempDir::new().unwrap();
        {
            let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
            backend.append("target", &ChatMessage::user("hi")).unwrap();
            backend
                .store_session_message(&peer_message(&backend, "d1", "target", "durable"))
                .unwrap();
            assert!(
                backend
                    .store_session_message(&peer_message(&backend, "d1", "target", "again"))
                    .is_err()
            );
        }
        let reopened = SqliteSessionBackend::new(tmp.path()).unwrap();
        let next = reopened
            .next_pending_session_message("target")
            .unwrap()
            .unwrap();
        assert_eq!(next.body, "durable");
    }

    #[test]
    #[cfg(feature = "session-messages")]
    fn a_message_for_a_missing_or_deleted_session_is_not_stored() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let missing = backend
            .store_session_message(&peer_message(&backend, "d0", "target", "early"))
            .unwrap_err();
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);

        backend.append("target", &ChatMessage::user("hi")).unwrap();
        assert!(backend.delete_session("target").unwrap());
        let deleted = backend
            .store_session_message(&peer_message(&backend, "d1", "target", "late"))
            .unwrap_err();
        assert_eq!(deleted.kind(), std::io::ErrorKind::NotFound);

        backend
            .append("target", &ChatMessage::user("recreated"))
            .unwrap();
        assert!(
            backend
                .next_pending_session_message("target")
                .unwrap()
                .is_none(),
            "a recreated session does not inherit a message sent to the deleted one"
        );
    }

    /// Every row addressed to `target`, received or pending.
    #[cfg(feature = "session-messages")]
    fn stored_message_rows(backend: &SqliteSessionBackend, target: &str) -> i64 {
        backend
            .conn
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM session_messages WHERE target_session_key = ?1",
                params![target],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// A session `target` owned by Alice holding one received and one
    /// pending message.
    #[cfg(feature = "session-messages")]
    fn session_with_received_and_pending_messages(backend: &SqliteSessionBackend) {
        backend.append("target", &ChatMessage::user("hi")).unwrap();
        backend
            .set_session_principal("target", "user:alice")
            .unwrap();
        backend
            .store_session_message(&peer_message(backend, "d-read", "target", "already read"))
            .unwrap();
        assert!(backend.mark_session_message_admitted("d-read").unwrap());
        backend
            .store_session_message(&peer_message(backend, "d-new", "target", "not read yet"))
            .unwrap();
        assert_eq!(stored_message_rows(backend, "target"), 2);
    }

    #[test]
    #[cfg(feature = "session-messages")]
    fn delete_session_removes_received_and_pending_messages() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        session_with_received_and_pending_messages(&backend);
        assert!(backend.delete_session("target").unwrap());
        assert_eq!(stored_message_rows(&backend, "target"), 0);
    }

    #[test]
    #[cfg(feature = "session-messages")]
    fn authorized_delete_removes_received_and_pending_messages() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        session_with_received_and_pending_messages(&backend);
        let authorize = |_owner: Option<&str>| -> std::io::Result<
            Box<dyn crate::session_backend::SessionEffectGuard>,
        > { Ok(Box::new(())) };
        assert!(
            backend
                .delete_session_authorized("target", Some("user:alice"), &authorize)
                .unwrap()
        );
        assert_eq!(stored_message_rows(&backend, "target"), 0);
    }

    #[test]
    #[cfg(feature = "session-messages")]
    fn owned_delete_removes_received_and_pending_messages() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        session_with_received_and_pending_messages(&backend);
        assert!(
            backend
                .delete_session_owned("target", "user:alice")
                .unwrap()
        );
        assert_eq!(stored_message_rows(&backend, "target"), 0);
    }

    #[test]
    #[cfg(feature = "session-messages")]
    fn stale_cleanup_removes_messages_so_a_reused_id_starts_empty() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        session_with_received_and_pending_messages(&backend);
        {
            let conn = backend.conn.lock();
            let old_time = (Utc::now() - Duration::hours(100)).to_rfc3339();
            conn.execute(
                "UPDATE session_metadata SET last_activity = ?1 WHERE session_key = 'target'",
                params![old_time],
            )
            .unwrap();
        }
        assert_eq!(backend.cleanup_stale(48).unwrap(), 1);
        assert_eq!(stored_message_rows(&backend, "target"), 0);

        backend
            .append("target", &ChatMessage::user("a new session"))
            .unwrap();
        assert!(
            backend
                .next_pending_session_message("target")
                .unwrap()
                .is_none(),
            "the reused id does not inherit the expired session's inbox"
        );
    }

    #[test]
    #[cfg(feature = "session-messages")]
    fn stale_cleanup_reports_a_failed_delete() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        session_with_received_and_pending_messages(&backend);
        {
            let conn = backend.conn.lock();
            let old_time = (Utc::now() - Duration::hours(100)).to_rfc3339();
            conn.execute(
                "UPDATE session_metadata SET last_activity = ?1 WHERE session_key = 'target'",
                params![old_time],
            )
            .unwrap();
            conn.execute(
                "ALTER TABLE session_messages RENAME COLUMN target_session_key TO broken_key",
                [],
            )
            .unwrap();
        }
        assert!(
            backend.cleanup_stale(48).is_err(),
            "a delete that fails is reported, not counted as cleaned"
        );
    }

    /// Make every inbox delete on this connection fail, after the transcript
    /// and metadata deletes have already run.
    #[cfg(feature = "session-messages")]
    fn fail_inbox_deletes(backend: &SqliteSessionBackend) {
        backend
            .conn
            .lock()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_inbox_delete BEFORE DELETE ON session_messages \
                 BEGIN SELECT RAISE(ABORT, 'injected inbox delete failure'); END;",
            )
            .unwrap();
    }

    /// The recipient's transcript, metadata and both inbox rows are all still
    /// present, so a failed removal rolled back as one unit.
    #[cfg(feature = "session-messages")]
    fn assert_target_session_intact(backend: &SqliteSessionBackend) {
        let conn = backend.conn.lock();
        let count = |sql: &str| -> i64 { conn.query_row(sql, [], |row| row.get(0)).unwrap() };
        assert_eq!(
            count("SELECT COUNT(*) FROM session_metadata WHERE session_key = 'target'"),
            1,
            "the metadata delete rolled back"
        );
        assert_eq!(
            count("SELECT COUNT(*) FROM sessions WHERE session_key = 'target'"),
            1,
            "the transcript delete rolled back"
        );
        assert_eq!(
            count("SELECT COUNT(*) FROM session_messages WHERE target_session_key = 'target'"),
            2,
            "no inbox row was removed"
        );
    }

    #[test]
    #[cfg(feature = "session-messages")]
    fn a_failed_inbox_delete_rolls_back_delete_session() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        session_with_received_and_pending_messages(&backend);
        fail_inbox_deletes(&backend);
        assert!(backend.delete_session("target").is_err());
        assert_target_session_intact(&backend);
    }

    #[test]
    #[cfg(feature = "session-messages")]
    fn a_failed_inbox_delete_rolls_back_reserved_delete() {
        let tmp = TempDir::new().unwrap();
        let backend = Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        session_with_received_and_pending_messages(&backend);
        let admission = backend
            .clone()
            .admit_session_deletion(&["target"], &|_| Ok(Box::new(())))
            .unwrap();
        fail_inbox_deletes(&backend);
        let error = admission.try_delete(&|_| Ok(Box::new(()))).unwrap_err();
        assert!(error.to_string().contains("injected inbox delete failure"));
        assert_target_session_intact(&backend);
    }

    #[test]
    #[cfg(feature = "session-messages")]
    fn a_failed_inbox_delete_rolls_back_owned_delete() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        session_with_received_and_pending_messages(&backend);
        fail_inbox_deletes(&backend);
        assert!(
            backend
                .delete_session_owned("target", "user:alice")
                .is_err()
        );
        assert_target_session_intact(&backend);
    }

    #[test]
    #[cfg(feature = "session-messages")]
    fn a_failed_inbox_delete_rolls_back_stale_cleanup() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        session_with_received_and_pending_messages(&backend);
        {
            let conn = backend.conn.lock();
            let old_time = (Utc::now() - Duration::hours(100)).to_rfc3339();
            conn.execute(
                "UPDATE session_metadata SET last_activity = ?1 WHERE session_key = 'target'",
                params![old_time],
            )
            .unwrap();
        }
        fail_inbox_deletes(&backend);
        assert!(backend.cleanup_stale(48).is_err());
        assert_target_session_intact(&backend);
    }

    #[test]
    #[cfg(feature = "session-messages")]
    fn deleting_a_session_drops_its_pending_messages() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("target", &ChatMessage::user("hi")).unwrap();
        backend
            .store_session_message(&peer_message(&backend, "d1", "target", "pending"))
            .unwrap();
        assert!(backend.delete_session("target").unwrap());
        backend
            .append("target", &ChatMessage::user("recreated"))
            .unwrap();
        assert!(
            backend
                .next_pending_session_message("target")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    #[cfg(not(feature = "session-messages"))]
    fn default_build_has_no_session_inbox() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let inbox_exists: bool = backend
            .conn
            .lock()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'session_messages')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!inbox_exists);
        backend
            .set_session_principal("target", "user:alice")
            .unwrap();
        assert!(backend.delete_session("target").unwrap());
        assert_eq!(
            backend
                .next_pending_session_message("target")
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::Unsupported
        );
    }

    #[test]
    #[cfg(not(feature = "session-messages"))]
    fn disabled_build_deletes_existing_inbox_on_all_recipient_removal_paths() {
        for path in [
            "direct",
            "owned",
            "owned-set",
            "authorized",
            "reserved",
            "expiry",
        ] {
            let tmp = TempDir::new().unwrap();
            {
                let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
                backend
                    .set_session_principal("target", "user:alice")
                    .unwrap();
                backend
                    .set_session_principal("other", "user:alice")
                    .unwrap();
                let conn = backend.conn.lock();
                conn.execute_batch(SESSION_INBOX_SCHEMA).unwrap();
                conn.execute_batch("INSERT INTO session_messages (delivery_id, source_session_key, target_session_key, body, accepted_at, admitted_at) VALUES
                    ('d1', 'source', 'target', 'pending', 'now', NULL),
                    ('d2', 'source', 'target', 'received', 'now', 'now'),
                    ('d3', 'target', 'other', 'other recipient', 'now', NULL);").unwrap();
                if path == "expiry" {
                    conn.execute("UPDATE session_metadata SET last_activity = ?1 WHERE session_key = 'target'", params![(Utc::now() - Duration::hours(100)).to_rfc3339()]).unwrap();
                }
            }
            {
                let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
                match path {
                    "direct" => assert!(backend.delete_session("target").unwrap()),
                    "owned" => assert!(
                        backend
                            .delete_session_owned("target", "user:alice")
                            .unwrap()
                    ),
                    "authorized" => assert!(
                        backend
                            .delete_session_authorized("target", Some("user:alice"), &|_| Ok(
                                Box::new(())
                            ))
                            .unwrap()
                    ),
                    "owned-set" => assert!(
                        backend
                            .delete_session_key_set_owned(&["target"], "user:alice")
                            .unwrap()
                    ),
                    "reserved" => {
                        let admission = Arc::new(backend)
                            .admit_session_deletion(&["target"], &|_| Ok(Box::new(())))
                            .unwrap();
                        assert!(admission.delete(&|_| Ok(Box::new(()))).unwrap());
                    }
                    "expiry" => assert_eq!(backend.cleanup_stale(48).unwrap(), 1),
                    _ => unreachable!(),
                }
            }
            let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
            backend
                .set_session_principal("target", "user:replacement")
                .unwrap();
            let conn = backend.conn.lock();
            conn.execute_batch(SESSION_INBOX_SCHEMA).unwrap();
            let remaining: Vec<String> = conn
                .prepare("SELECT delivery_id FROM session_messages ORDER BY id")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(remaining, ["d3"], "{path}");
        }
    }

    #[test]
    #[cfg(feature = "session-messages")]
    fn bound_message_roundtrips_and_admits_once() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("target", &ChatMessage::user("hi")).unwrap();
        let message = peer_message(&backend, "bound", "target", "hello");
        backend.store_session_message(&message).unwrap();
        let pending = backend
            .next_pending_session_message("target")
            .unwrap()
            .unwrap();
        assert_eq!(pending, message);
        assert!(
            backend
                .mark_session_message_admitted_authorized(&pending, &|_| Ok(Box::new(())))
                .unwrap()
        );
        assert!(
            !backend
                .mark_session_message_admitted_authorized(&pending, &|_| Ok(Box::new(())))
                .unwrap()
        );
    }

    #[test]
    #[cfg(feature = "session-messages")]
    fn legacy_inbox_migrates_without_granting_unbound_mail_admission() {
        let tmp = TempDir::new().unwrap();
        {
            let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
            backend.append("target", &ChatMessage::user("hi")).unwrap();
            let message = peer_message(&backend, "legacy", "target", "old mail");
            let conn = backend.conn.lock();
            conn.execute_batch(
                "DROP TABLE session_messages;
                 CREATE TABLE session_messages (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    delivery_id TEXT NOT NULL UNIQUE,
                    source_session_key TEXT NOT NULL,
                    target_session_key TEXT NOT NULL,
                    body TEXT NOT NULL,
                    accepted_at TEXT NOT NULL,
                    source_agent_alias TEXT,
                    target_agent_alias TEXT,
                    admitted_at TEXT
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_messages (delivery_id, source_session_key, target_session_key,
                 body, accepted_at, source_agent_alias, target_agent_alias)
                 VALUES ('legacy', 'source_session', 'target', 'old mail', ?1, 'agent', 'agent')",
                params![message.accepted_at.to_rfc3339()],
            )
            .unwrap();
        }
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert!(
            backend
                .next_pending_session_message("target")
                .unwrap()
                .is_none()
        );
        let mut legacy = peer_message(&backend, "legacy", "target", "old mail");
        legacy.binding = None;
        assert_eq!(
            backend
                .mark_session_message_admitted_authorized(&legacy, &|_| Ok(Box::new(())))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
        let valid = peer_message(&backend, "valid", "target", "new mail");
        backend.store_session_message(&valid).unwrap();
        assert_eq!(
            backend.next_pending_session_message("target").unwrap(),
            Some(valid)
        );
    }

    #[test]
    #[cfg(feature = "session-messages")]
    fn message_binding_rejects_ownership_change_before_enqueue() {
        for key in ["source_session", "target"] {
            let tmp = TempDir::new().unwrap();
            let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
            backend.append("target", &ChatMessage::user("hi")).unwrap();
            let message = peer_message(&backend, "bound", "target", "hello");
            backend
                .set_session_principal(key, "user:new-owner")
                .unwrap();
            assert_eq!(
                backend.store_session_message(&message).unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
            assert!(
                backend
                    .next_pending_session_message("target")
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    #[cfg(feature = "session-messages")]
    fn message_binding_rechecks_live_identities_at_admission() {
        for (key, change) in [
            ("source_session", "owner"),
            ("target", "owner"),
            ("source_session", "alias"),
            ("target", "alias"),
            ("target", "created_at"),
        ] {
            let tmp = TempDir::new().unwrap();
            let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
            backend.append("target", &ChatMessage::user("hi")).unwrap();
            let message = peer_message(&backend, "bound", "target", "hello");
            backend.store_session_message(&message).unwrap();
            match change {
                "owner" => backend
                    .set_session_principal(key, "user:new-owner")
                    .unwrap(),
                "alias" => backend.set_session_agent_alias(key, "new-agent").unwrap(),
                "created_at" => {
                    backend
                        .conn
                        .lock()
                        .execute(
                            "UPDATE session_metadata SET created_at = ?1 WHERE session_key = ?2",
                            params![(Utc::now() + Duration::seconds(1)).to_rfc3339(), key],
                        )
                        .unwrap();
                }
                _ => unreachable!(),
            }
            assert_eq!(
                backend
                    .mark_session_message_admitted_authorized(&message, &|_| Ok(Box::new(())))
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::PermissionDenied,
                "{key}: {change}"
            );
            let pending = backend.next_pending_session_message("target").unwrap();
            if key == "target" {
                assert!(
                    pending.is_none(),
                    "mail with a stale recipient binding is skipped"
                );
            } else {
                assert_eq!(pending, Some(message));
            }
        }
    }

    #[test]
    #[cfg(feature = "session-messages")]
    fn accepted_mail_keeps_its_sender_identity_after_deletion_and_reuse() {
        for reuse in [false, true] {
            let tmp = TempDir::new().unwrap();
            let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
            backend
                .set_session_principal("source_session", "user:alice")
                .unwrap();
            backend
                .set_session_principal("target", "user:alice")
                .unwrap();
            let message = peer_message(&backend, "bound", "target", "hello");
            backend.store_session_message(&message).unwrap();
            assert!(backend.delete_session("source_session").unwrap());
            if reuse {
                backend
                    .set_session_principal("source_session", "user:bob")
                    .unwrap();
                backend
                    .set_session_agent_alias("source_session", "other-agent")
                    .unwrap();
                backend.conn.lock().execute("UPDATE session_metadata SET created_at = ?1 WHERE session_key = 'source_session'", params![(message.binding.as_ref().unwrap().source_created_at + Duration::seconds(1)).to_rfc3339()]).unwrap();
            }
            let pending = backend
                .next_pending_session_message("target")
                .unwrap()
                .unwrap();
            assert_eq!(pending, message);
            let mut forged = pending.clone();
            forged.body = "forged".into();
            assert!(
                !backend
                    .mark_session_message_admitted_authorized(&forged, &|_| Ok(Box::new(())))
                    .unwrap()
            );
            assert_eq!(
                backend.next_pending_session_message("target").unwrap(),
                Some(message.clone())
            );
            assert!(
                backend
                    .mark_session_message_admitted_authorized(&pending, &|owner| {
                        assert_eq!(owner, Some("user:alice"));
                        Ok(Box::new(()))
                    })
                    .unwrap()
            );
            assert!(
                backend
                    .next_pending_session_message("target")
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    #[cfg(feature = "session-messages")]
    fn live_message_authorization_refusal_prevents_enqueue_and_admission() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend
            .set_session_principal("source_session", "user:alice")
            .unwrap();
        backend
            .set_session_principal("target", "user:alice")
            .unwrap();
        let message = peer_message(&backend, "bound", "target", "hello");
        let refuse = |owner: Option<&str>| -> std::io::Result<Box<dyn crate::session_backend::SessionEffectGuard>> {
            assert_eq!(owner, Some("user:alice"));
            Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "live permission revoked"))
        };
        assert_eq!(
            backend
                .store_session_message_authorized(&message, &refuse)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert!(
            backend
                .next_pending_session_message("target")
                .unwrap()
                .is_none()
        );
        backend.store_session_message(&message).unwrap();
        assert_eq!(
            backend
                .mark_session_message_admitted_authorized(&message, &refuse)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            backend
                .next_pending_session_message("target")
                .unwrap()
                .unwrap(),
            message
        );
    }

    #[test]
    #[cfg(feature = "session-messages")]
    fn message_admission_write_failure_is_reported_and_remains_pending() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("target", &ChatMessage::user("hi")).unwrap();
        let message = peer_message(&backend, "bound", "target", "hello");
        backend.store_session_message(&message).unwrap();
        backend
            .conn
            .lock()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_inbox_admit BEFORE UPDATE ON session_messages \
             BEGIN SELECT RAISE(ABORT, 'injected admission write failure'); END;",
            )
            .unwrap();
        assert!(
            backend
                .mark_session_message_admitted_authorized(&message, &|_| Ok(Box::new(())))
                .is_err()
        );
        assert_eq!(
            backend
                .next_pending_session_message("target")
                .unwrap()
                .unwrap(),
            message
        );
    }

    /// Build the earlier candidate's unbound attachment shape without changing
    /// unrelated metadata columns; concurrent migration tests isolate this DDL.
    fn legacy_prompt_connection(workspace: &Path) -> Connection {
        let conn = Connection::open(workspace.join("sessions/sessions.db")).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             ALTER TABLE session_prompts DROP COLUMN prompt_incarnation;",
        )
        .unwrap();
        conn
    }

    fn prompt_row_count(conn: &Connection, key: &str) -> usize {
        conn.query_row(
            "SELECT COUNT(*) FROM session_prompts WHERE session_key = ?1",
            [key],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn round_trip_sqlite() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend
            .append("user1", &ChatMessage::user("hello"))
            .unwrap();
        backend
            .append("user1", &ChatMessage::assistant("hi"))
            .unwrap();

        let msgs = backend.load("user1");
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].role, "user");
        assert_eq!(msgs[1].role, "assistant");
    }

    #[test]
    fn session_prompts_persist_across_restart_and_are_isolated() {
        let tmp = TempDir::new().unwrap();
        {
            let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
            backend
                .append("first", &ChatMessage::user("hello"))
                .unwrap();
            backend
                .append("second", &ChatMessage::user("hello"))
                .unwrap();
            assert_eq!(
                backend
                    .set_session_prompt("first", "task.primary", "keep the current task")
                    .unwrap(),
                SessionPromptSetOutcome::Created
            );
            assert_eq!(
                backend
                    .set_session_prompt("second", "task.primary", "separate task")
                    .unwrap(),
                SessionPromptSetOutcome::Created
            );
        }

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert_eq!(
            backend.list_session_prompts("first").unwrap()[0].content,
            "keep the current task"
        );
        assert_eq!(
            backend.list_session_prompts("second").unwrap()[0].content,
            "separate task"
        );
    }

    #[test]
    fn session_prompts_follow_chat_agent_reassignment_without_reset() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.set_session_agent_alias("chat", "agent-a").unwrap();
        let owner = backend.admit_session_prompt_owner("chat").unwrap();
        backend
            .append("chat", &ChatMessage::user("continue task"))
            .unwrap();
        backend
            .set_session_prompt_for_owner(&owner, "task", "retained continuity", None)
            .unwrap();

        backend.set_session_agent_alias("chat", "agent-b").unwrap();
        assert!(backend.admit_session_prompt_owner("chat").unwrap() == owner);
        assert_eq!(
            backend.get_session_agent_alias("chat").unwrap().as_deref(),
            Some("agent-b")
        );
        assert_eq!(backend.load("chat")[0].content, "continue task");
        let snapshot =
            crate::session_prompts::load_session_prompt_snapshot(&backend, &owner).unwrap();
        assert!(snapshot.owner == owner);
        assert!(snapshot.rendered.contains("retained continuity"));
        assert!(
            backend
                .list_session_prompts("other-chat")
                .unwrap()
                .is_empty()
        );

        drop(backend);
        let reopened = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert!(reopened.admit_session_prompt_owner("chat").unwrap() == owner);
        assert_eq!(
            reopened.get_session_agent_alias("chat").unwrap().as_deref(),
            Some("agent-b")
        );
        assert_eq!(
            reopened.list_session_prompts_for_owner(&owner).unwrap()[0].content,
            "retained continuity"
        );
    }

    #[test]
    fn session_prompt_owner_survives_restart_but_not_reset_or_key_reuse() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let owner = backend.admit_session_prompt_owner("first").unwrap();
        backend
            .set_session_prompt_for_owner(&owner, "task", "original", None)
            .unwrap();
        let reopened = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert_eq!(
            reopened.list_session_prompts_for_owner(&owner).unwrap()[0].content,
            "original"
        );

        reopened.reset_session("first").unwrap();
        assert!(backend.list_session_prompts_for_owner(&owner).is_err());
        assert!(
            backend
                .set_session_prompt_for_owner(&owner, "task", "stale", None)
                .is_err()
        );
        assert!(
            backend
                .delete_session_prompt_for_owner(&owner, "task")
                .is_err()
        );
        let successor = reopened.admit_session_prompt_owner("first").unwrap();
        reopened
            .set_session_prompt_for_owner(&successor, "task", "after reset", None)
            .unwrap();
        backend.delete_session("first").unwrap();
        assert!(
            backend
                .set_session_prompt_for_owner(&successor, "task", "stale", None)
                .is_err()
        );
        assert!(!backend.session_exists("first"));

        let replacement = reopened
            .append_with_session_prompt_owner("first", &ChatMessage::user("new task"))
            .unwrap();
        reopened
            .set_session_prompt_for_owner(&replacement, "task", "replacement", None)
            .unwrap();
        for stale in [&owner, &successor] {
            assert!(backend.list_session_prompts_for_owner(stale).is_err());
            assert!(
                backend
                    .set_session_prompt_for_owner(stale, "task", "stale", None)
                    .is_err()
            );
            assert!(
                backend
                    .delete_session_prompt_for_owner(stale, "task")
                    .is_err()
            );
        }
        assert_eq!(
            backend.list_session_prompts("first").unwrap()[0].content,
            "replacement"
        );
        assert_eq!(backend.load("first")[0].content, "new task");
    }

    #[test]
    fn session_prompt_owner_migrates_existing_metadata_without_rotating_on_reopen() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend
            .append("legacy", &ChatMessage::user("retained"))
            .unwrap();
        backend
            .set_session_prompt("legacy", "task", "retained prompt")
            .unwrap();
        drop(backend);
        {
            // Real legacy databases had neither binding column. Dropping only
            // metadata identity would instead make existing bound rows stale.
            let conn = legacy_prompt_connection(tmp.path());
            conn.execute_batch("DROP TRIGGER session_metadata_prompt_owner; ALTER TABLE session_metadata DROP COLUMN prompt_incarnation;").unwrap();
        }
        let migrated = SqliteSessionBackend::new(tmp.path()).unwrap();
        let owner = migrated.admit_session_prompt_owner("legacy").unwrap();
        assert_eq!(migrated.load("legacy")[0].content, "retained");
        assert_eq!(
            migrated.list_session_prompts_for_owner(&owner).unwrap()[0].content,
            "retained prompt"
        );
        drop(migrated);
        let reopened = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert!(reopened.list_session_prompts_for_owner(&owner).is_ok());
    }

    #[test]
    fn session_prompt_migration_adopts_valid_legacy_rows_and_purges_orphans() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let kept = backend.admit_session_prompt_owner("kept").unwrap();
        for key in ["kept", "gone"] {
            backend
                .set_session_prompt(key, "task", "retained text")
                .unwrap();
        }
        let before = backend.list_session_prompts_for_owner(&kept).unwrap();
        drop(backend);
        {
            let conn = legacy_prompt_connection(tmp.path());
            conn.execute(
                "DELETE FROM session_metadata WHERE session_key = 'gone'",
                [],
            )
            .unwrap();
            assert_eq!(prompt_row_count(&conn, "gone"), 1);
        }
        let migrated = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert!(migrated.admit_session_prompt_owner("kept").unwrap() == kept);
        assert_eq!(
            migrated.list_session_prompts_for_owner(&kept).unwrap(),
            before
        );
        assert_eq!(prompt_row_count(&migrated.conn.lock(), "gone"), 0);
        let gone = migrated.admit_session_prompt_owner("gone").unwrap();
        assert!(
            migrated
                .list_session_prompts_for_owner(&gone)
                .unwrap()
                .is_empty()
        );
        drop(migrated);
        let reopened = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert!(reopened.admit_session_prompt_owner("kept").unwrap() == kept);
        assert_eq!(
            reopened.list_session_prompts_for_owner(&kept).unwrap(),
            before
        );
        assert_eq!(prompt_row_count(&reopened.conn.lock(), "gone"), 0);
    }

    #[test]
    fn session_prompt_successor_excludes_fk_disabled_predecessor_rows_and_bounds() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let old = backend.admit_session_prompt_owner("chat").unwrap();
        let full = "x".repeat(MAX_SESSION_PROMPT_BYTES);
        for id in ["task", "second", "third", "fourth"] {
            backend
                .set_session_prompt_for_owner(&old, id, &full, None)
                .unwrap();
        }
        backend
            .set_session_prompt("other", "task", "other session")
            .unwrap();
        let control = backend.list_session_prompts("other").unwrap();
        let raw = Connection::open(tmp.path().join("sessions/sessions.db")).unwrap();
        raw.execute_batch(
            "PRAGMA foreign_keys = OFF;
             DELETE FROM session_metadata WHERE session_key = 'chat';
             INSERT INTO session_metadata (session_key, created_at, last_activity)
             VALUES ('chat', 'replacement', 'replacement');",
        )
        .unwrap();
        let current = backend.admit_session_prompt_owner("chat").unwrap();
        assert!(old != current);
        assert!(backend.list_session_prompts_for_owner(&old).is_err());
        assert!(
            backend
                .set_session_prompt_for_owner(&old, "task", "stale", None)
                .is_err()
        );
        assert!(
            backend
                .delete_session_prompt_for_owner(&old, "task")
                .is_err()
        );
        assert!(
            backend
                .list_session_prompts_for_owner(&current)
                .unwrap()
                .is_empty()
        );
        assert!(backend.list_session_prompts("chat").unwrap().is_empty());
        assert!(!backend.delete_session_prompt("chat", "task").unwrap());
        assert!(
            !backend
                .delete_session_prompt_for_owner(&current, "task")
                .unwrap()
        );
        assert_eq!(prompt_row_count(&raw, "chat"), MAX_SESSION_PROMPTS);
        raw.execute(
            "UPDATE session_prompts SET prompt_incarnation = NULL WHERE session_key = ?1 AND prompt_id = ?2",
            params!["chat", "second"],
        )
        .unwrap();
        assert!(
            !backend
                .delete_session_prompt_for_owner(&current, "second")
                .unwrap()
        );
        assert!(
            backend
                .list_session_prompts_for_owner(&current)
                .unwrap()
                .is_empty()
        );
        assert_eq!(prompt_row_count(&raw, "chat"), MAX_SESSION_PROMPTS);

        let one = render_session_prompts(&[SessionPrompt {
            id: "task".into(),
            content: full.clone(),
            updated_at: String::new(),
        }]);
        assert_eq!(
            backend
                .set_session_prompt_for_owner(
                    &current,
                    "task",
                    &full,
                    Some(SessionPromptBudget::new(0, one.chars().count() + 2)),
                )
                .unwrap(),
            SessionPromptSetOutcome::Created
        );
        for id in ["second", "third", "fourth"] {
            assert_eq!(
                backend
                    .set_session_prompt_for_owner(&current, id, &full, None)
                    .unwrap(),
                SessionPromptSetOutcome::Created
            );
        }
        assert!(
            backend
                .set_session_prompt_for_owner(&current, "fifth", "too many", None)
                .is_err()
        );
        assert_eq!(backend.list_session_prompts("other").unwrap(), control);
        drop(raw);
        drop(backend);
        let reopened = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert_eq!(
            reopened
                .list_session_prompts_for_owner(&current)
                .unwrap()
                .len(),
            MAX_SESSION_PROMPTS
        );
        let conn = reopened.conn.lock();
        assert_eq!(prompt_row_count(&conn, "chat"), MAX_SESSION_PROMPTS);
        let bound: usize = conn.query_row(
            "SELECT COUNT(*) FROM session_prompts WHERE session_key = ?1 AND prompt_incarnation = ?2",
            params![current.session_key, current.incarnation], |row| row.get(0),
        ).unwrap();
        assert_eq!(bound, MAX_SESSION_PROMPTS);
        drop(conn);
        assert_eq!(reopened.list_session_prompts("other").unwrap(), control);
    }

    #[test]
    fn session_prompt_open_purges_bound_rows_after_fk_disabled_owner_deletion() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend
            .set_session_prompt("gone", "task", "old lifetime")
            .unwrap();
        drop(backend);
        {
            let raw = Connection::open(tmp.path().join("sessions/sessions.db")).unwrap();
            raw.execute_batch("PRAGMA foreign_keys = OFF; DELETE FROM session_metadata WHERE session_key = 'gone';").unwrap();
            assert_eq!(prompt_row_count(&raw, "gone"), 1);
        }
        let reopened = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert_eq!(prompt_row_count(&reopened.conn.lock(), "gone"), 0);
        let owner = reopened.admit_session_prompt_owner("gone").unwrap();
        assert!(
            reopened
                .list_session_prompts_for_owner(&owner)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn session_prompt_additive_schema_keeps_legacy_upsert_compatible() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let owner = backend.admit_session_prompt_owner("chat").unwrap();
        backend
            .set_session_prompt_for_owner(&owner, "task", "initial", None)
            .unwrap();
        let raw = Connection::open(tmp.path().join("sessions/sessions.db")).unwrap();
        // Exact pre-binding INSERT: new rows are unbound, while conflict
        // updates keep the existing binding. Mixed-version use is unsupported.
        let old_upsert = "INSERT INTO session_prompts (session_key, prompt_id, content, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?4) ON CONFLICT(session_key, prompt_id) DO UPDATE SET content = excluded.content, updated_at = excluded.updated_at";
        for (id, content) in [("task", "updated"), ("new", "legacy-created")] {
            raw.execute(old_upsert, params!["chat", id, content, "legacy timestamp"])
                .unwrap();
        }
        let visible = backend.list_session_prompts_for_owner(&owner).unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].content, "updated");
        assert_eq!(visible[0].updated_at, "legacy timestamp");
        let unbound: bool = raw
            .query_row(
                "SELECT prompt_incarnation IS NULL FROM session_prompts WHERE prompt_id = 'new'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(unbound);
        drop(raw);
        drop(backend);
        let reopened = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert!(reopened.admit_session_prompt_owner("chat").unwrap() == owner);
        let visible = reopened.list_session_prompts_for_owner(&owner).unwrap();
        assert_eq!(visible.len(), 2);
        assert_eq!(visible[0].content, "legacy-created");
        assert_eq!(visible[1].content, "updated");
        assert!(
            visible
                .iter()
                .all(|prompt| prompt.updated_at == "legacy timestamp")
        );
    }

    #[test]
    fn session_prompt_concurrent_legacy_opens_serialize_binding_migration() {
        for missing_metadata_binding in [false, true] {
            let tmp = TempDir::new().unwrap();
            let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
            let owner = backend.admit_session_prompt_owner("chat").unwrap();
            backend
                .set_session_prompt_for_owner(&owner, "task", "retained", None)
                .unwrap();
            drop(backend);
            let raw = legacy_prompt_connection(tmp.path());
            if missing_metadata_binding {
                raw.execute_batch(
                    "DROP TRIGGER session_metadata_prompt_owner;
                 ALTER TABLE session_metadata DROP COLUMN prompt_incarnation;",
                )
                .unwrap();
            }
            drop(raw);
            let barrier = Arc::new(Barrier::new(3));
            std::thread::scope(|scope| {
                let mut handles = Vec::new();
                for _ in 0..2 {
                    let start = Arc::clone(&barrier);
                    let root = tmp.path();
                    handles.push(scope.spawn(move || {
                        start.wait();
                        SqliteSessionBackend::new(root)
                    }));
                }
                barrier.wait();
                let mut migrated_owner = None;
                for handle in handles {
                    let opened = handle.join().unwrap().unwrap();
                    let current = opened.admit_session_prompt_owner("chat").unwrap();
                    if !missing_metadata_binding {
                        assert!(current == owner);
                    }
                    if let Some(previous) = &migrated_owner {
                        assert!(*previous == current);
                    }
                    assert_eq!(
                        opened.list_session_prompts_for_owner(&current).unwrap()[0].content,
                        "retained"
                    );
                    assert_eq!(prompt_row_count(&opened.conn.lock(), "chat"), 1);
                    migrated_owner = Some(current);
                }
            });
        }
    }

    #[test]
    fn session_prompt_failed_migration_rolls_back_both_binding_columns() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend
            .set_session_prompt("kept", "task", "retained")
            .unwrap();
        backend
            .set_session_prompt("gone", "task", "orphan")
            .unwrap();
        drop(backend);
        let raw = legacy_prompt_connection(tmp.path());
        raw.execute_batch(
            "DROP TRIGGER session_metadata_prompt_owner;
             ALTER TABLE session_metadata DROP COLUMN prompt_incarnation;
             DELETE FROM session_metadata WHERE session_key = 'gone';
             CREATE TRIGGER reject_prompt_reconciliation BEFORE DELETE ON session_prompts
             BEGIN SELECT RAISE(ABORT, 'test failure'); END;",
        )
        .unwrap();

        assert!(SqliteSessionBackend::new(tmp.path()).is_err());
        for table in ["session_metadata", "session_prompts"] {
            let has_binding: bool = raw.query_row(
                "SELECT COUNT(*) > 0 FROM pragma_table_info(?1) WHERE name = 'prompt_incarnation'",
                [table], |row| row.get(0),
            ).unwrap();
            assert!(
                !has_binding,
                "failed migration retained {table} binding column"
            );
        }
        assert_eq!(prompt_row_count(&raw, "kept"), 1);
        assert_eq!(prompt_row_count(&raw, "gone"), 1);
        raw.execute_batch("DROP TRIGGER reject_prompt_reconciliation")
            .unwrap();
        drop(raw);

        let migrated = SqliteSessionBackend::new(tmp.path()).unwrap();
        let owner = migrated.admit_session_prompt_owner("kept").unwrap();
        assert_eq!(
            migrated.list_session_prompts_for_owner(&owner).unwrap()[0].content,
            "retained"
        );
        assert_eq!(prompt_row_count(&migrated.conn.lock(), "gone"), 0);
        drop(migrated);
        let reopened = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert!(reopened.admit_session_prompt_owner("kept").unwrap() == owner);
        assert_eq!(
            reopened.list_session_prompts_for_owner(&owner).unwrap()[0].content,
            "retained"
        );
    }

    #[test]
    fn session_prompt_failed_reconciliation_rolls_back_schema_and_rows_then_retries() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let owner = backend.admit_session_prompt_owner("kept").unwrap();
        for key in ["kept", "gone"] {
            backend.set_session_prompt(key, "task", "retained").unwrap();
        }
        drop(backend);
        let raw = legacy_prompt_connection(tmp.path());
        raw.execute_batch(
            "DELETE FROM session_metadata WHERE session_key = 'gone';
             CREATE TRIGGER reject_prompt_reconciliation BEFORE DELETE ON session_prompts
             BEGIN SELECT RAISE(ABORT, 'test failure'); END;",
        )
        .unwrap();
        assert!(SqliteSessionBackend::new(tmp.path()).is_err());
        let has_binding: bool = raw.query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info('session_prompts') WHERE name = 'prompt_incarnation'",
            [], |row| row.get(0),
        ).unwrap();
        assert!(!has_binding);
        assert_eq!(prompt_row_count(&raw, "gone"), 1);
        assert_eq!(prompt_row_count(&raw, "kept"), 1);
        assert!(SqliteSessionBackend::prompt_owner_on(&raw, "kept").unwrap() == owner);
        raw.execute_batch("DROP TRIGGER reject_prompt_reconciliation")
            .unwrap();
        drop(raw);
        let migrated = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert_eq!(prompt_row_count(&migrated.conn.lock(), "gone"), 0);
        assert_eq!(
            migrated.list_session_prompts_for_owner(&owner).unwrap()[0].content,
            "retained"
        );
    }

    #[test]
    fn session_prompt_open_purges_bound_mismatches_instead_of_readopting_them() {
        for lose_metadata_identity in [false, true] {
            let tmp = TempDir::new().unwrap();
            let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
            let old = backend.admit_session_prompt_owner("chat").unwrap();
            backend
                .set_session_prompt_for_owner(&old, "task", "old lifetime", None)
                .unwrap();
            drop(backend);
            {
                let raw = Connection::open(tmp.path().join("sessions/sessions.db")).unwrap();
                if lose_metadata_identity {
                    // A previously bound row is not legacy just because its
                    // parent's identity column was replaced externally.
                    raw.execute_batch("DROP TRIGGER session_metadata_prompt_owner; ALTER TABLE session_metadata DROP COLUMN prompt_incarnation;").unwrap();
                } else {
                    raw.execute_batch("UPDATE session_metadata SET prompt_incarnation = 'replacement' WHERE session_key = 'chat';").unwrap();
                }
            }
            let reopened = SqliteSessionBackend::new(tmp.path()).unwrap();
            let current = reopened.admit_session_prompt_owner("chat").unwrap();
            assert!(old != current);
            assert!(reopened.list_session_prompts_for_owner(&old).is_err());
            assert!(
                reopened
                    .list_session_prompts_for_owner(&current)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(prompt_row_count(&reopened.conn.lock(), "chat"), 0);
        }
    }

    #[test]
    fn session_prompt_owner_reset_failure_preserves_the_original_owner_and_collection() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let owner = backend
            .append_with_session_prompt_owner("chat", &ChatMessage::user("retained"))
            .unwrap();
        backend
            .set_session_prompt_for_owner(&owner, "task", "retained prompt", None)
            .unwrap();
        backend.conn.lock().execute_batch(
            "CREATE TRIGGER reject_owner_rotation BEFORE UPDATE OF prompt_incarnation ON session_metadata
             BEGIN SELECT RAISE(ABORT, 'injected owner rotation failure'); END;",
        ).unwrap();
        assert!(backend.reset_session("chat").is_err());
        assert_eq!(backend.load("chat")[0].content, "retained");
        assert_eq!(
            backend.list_session_prompts_for_owner(&owner).unwrap()[0].content,
            "retained prompt"
        );
        backend
            .set_session_prompt_for_owner(&owner, "task", "still usable", None)
            .unwrap();
    }

    #[test]
    fn session_prompt_can_create_its_session_owner_before_first_message() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        assert_eq!(
            backend
                .set_session_prompt("new-session", "task", "start here")
                .unwrap(),
            SessionPromptSetOutcome::Created
        );
        assert!(backend.session_exists("new-session"));
        assert_eq!(
            backend.list_session_prompts("new-session").unwrap().len(),
            1
        );
    }

    #[test]
    fn session_prompts_enforce_count_and_byte_bounds_transactionally() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend
            .append("session", &ChatMessage::user("hello"))
            .unwrap();

        for id in ["one", "two", "three", "four"] {
            backend.set_session_prompt("session", id, "x").unwrap();
        }
        assert!(backend.set_session_prompt("session", "five", "x").is_err());
        assert_eq!(
            backend.list_session_prompts("session").unwrap().len(),
            MAX_SESSION_PROMPTS
        );

        assert_eq!(
            backend
                .set_session_prompt("session", "one", &"x".repeat(MAX_SESSION_PROMPT_BYTES))
                .unwrap(),
            SessionPromptSetOutcome::Updated
        );
        assert_eq!(
            backend
                .set_session_prompt("session", "two", &"é".repeat(MAX_SESSION_PROMPT_BYTES / 2))
                .unwrap(),
            SessionPromptSetOutcome::Updated
        );
        assert!(
            backend
                .set_session_prompt(
                    "session",
                    "two",
                    &"é".repeat(MAX_SESSION_PROMPT_BYTES / 2 + 1)
                )
                .is_err()
        );
        assert_eq!(
            backend.list_session_prompts("session").unwrap()[3].content,
            "é".repeat(MAX_SESSION_PROMPT_BYTES / 2)
        );
    }

    #[test]
    fn session_prompt_budget_admission_is_atomic_per_session() {
        let tmp = TempDir::new().unwrap();
        let backend = Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        let content = "keep the current task";
        let one_prompt = render_session_prompts(&[SessionPrompt {
            id: "first".to_string(),
            content: content.to_string(),
            updated_at: String::new(),
        }]);
        let budget = SessionPromptBudget::new(0, one_prompt.chars().count() + 2);
        let start = Arc::new(Barrier::new(3));

        std::thread::scope(|scope| {
            let first_backend = Arc::clone(&backend);
            let first_start = Arc::clone(&start);
            let first = scope.spawn(move || {
                first_start.wait();
                first_backend.set_session_prompt_with_budget(
                    "session",
                    "first",
                    content,
                    Some(budget),
                )
            });
            let second_backend = Arc::clone(&backend);
            let second_start = Arc::clone(&start);
            let second = scope.spawn(move || {
                second_start.wait();
                second_backend.set_session_prompt_with_budget(
                    "session",
                    "second",
                    content,
                    Some(budget),
                )
            });

            start.wait();
            let successes = [first.join().unwrap(), second.join().unwrap()]
                .into_iter()
                .filter(std::result::Result::is_ok)
                .count();
            assert_eq!(successes, 1);
        });
        assert_eq!(backend.list_session_prompts("session").unwrap().len(), 1);
    }

    #[test]
    fn reset_and_delete_session_remove_prompt_attachments() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend
            .append("reset", &ChatMessage::user("hello"))
            .unwrap();
        backend
            .set_session_prompt("reset", "task", "current task")
            .unwrap();
        let transcript = backend.transcript_token("reset").unwrap();
        assert!(
            backend
                .set_generated_session_title("reset", "Old topic", Some(transcript))
                .unwrap()
        );
        backend.set_session_name("reset", "Kept").unwrap();

        assert_eq!(backend.reset_session("reset").unwrap(), 1);
        assert_eq!(backend.transcript_token("reset"), Some(transcript + 1));
        assert!(backend.list_session_prompts("reset").unwrap().is_empty());
        let meta = backend.get_session_metadata("reset").unwrap();
        assert_eq!(meta.title, None);
        assert_eq!(meta.name.as_deref(), Some("Kept"));

        backend
            .set_session_prompt("reset", "task", "new task")
            .unwrap();
        assert!(backend.delete_session("reset").unwrap());
        assert!(backend.list_session_prompts("reset").unwrap().is_empty());
    }

    #[test]
    fn reset_session_clears_trim_breadcrumb_even_when_already_empty() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend
            .append("session", &ChatMessage::user("hello"))
            .unwrap();
        backend
            .set_session_trim_breadcrumb("session", true)
            .unwrap();
        assert_eq!(backend.reset_session("session").unwrap(), 1);
        assert_eq!(
            backend.get_session_trim_breadcrumb("session").unwrap(),
            None
        );

        backend
            .set_session_trim_breadcrumb("session", true)
            .unwrap();
        assert_eq!(backend.reset_session("session").unwrap(), 0);
        assert_eq!(
            backend.get_session_trim_breadcrumb("session").unwrap(),
            None
        );
    }

    #[test]
    fn reset_session_rolls_back_transcript_prompts_and_breadcrumb_on_metadata_failure() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend
            .append("session", &ChatMessage::user("hello"))
            .unwrap();
        backend
            .set_session_prompt("session", "task", "current task")
            .unwrap();
        backend
            .set_session_trim_breadcrumb("session", true)
            .unwrap();
        let transcript = backend.transcript_token("session").unwrap();
        assert!(
            backend
                .set_generated_session_title("session", "Original topic", Some(transcript))
                .unwrap()
        );
        {
            let conn = backend.conn.lock();
            conn.execute_batch(
                "CREATE TRIGGER reject_session_reset BEFORE UPDATE ON session_metadata \
                 BEGIN SELECT RAISE(ABORT, 'test failure'); END;",
            )
            .unwrap();
        }

        assert!(backend.reset_session("session").is_err());
        assert_eq!(backend.transcript_token("session"), Some(transcript));
        assert_eq!(backend.load("session").len(), 1);
        assert_eq!(backend.list_session_prompts("session").unwrap().len(), 1);
        assert_eq!(
            backend
                .get_session_metadata("session")
                .unwrap()
                .title
                .as_deref(),
            Some("Original topic")
        );
        assert_eq!(
            backend.get_session_trim_breadcrumb("session").unwrap(),
            Some(true)
        );
    }

    #[test]
    fn delete_session_rolls_back_when_metadata_deletion_fails() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend
            .append("session", &ChatMessage::user("hello"))
            .unwrap();
        backend
            .set_session_prompt("session", "task", "current task")
            .unwrap();
        {
            let conn = backend.conn.lock();
            conn.execute_batch(
                "CREATE TRIGGER reject_session_delete BEFORE DELETE ON session_metadata \
                 BEGIN SELECT RAISE(ABORT, 'test failure'); END;",
            )
            .unwrap();
        }

        assert!(backend.delete_session("session").is_err());
        assert!(backend.session_exists("session"));
        assert_eq!(backend.load("session").len(), 1);
        assert_eq!(backend.list_session_prompts("session").unwrap().len(), 1);
    }

    #[test]
    fn delete_session_key_set_rolls_back_when_a_later_alias_fails() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let keys = ["raw-session", "rpc_raw-session", "gw_raw-session"];
        for key in keys {
            backend.append(key, &ChatMessage::user("hello")).unwrap();
            backend
                .set_session_prompt(key, "task", "current task")
                .unwrap();
        }
        {
            let conn = backend.conn.lock();
            conn.execute_batch(
                "CREATE TRIGGER reject_gateway_alias_delete BEFORE DELETE ON session_metadata \
                 WHEN OLD.session_key = 'gw_raw-session' \
                 BEGIN SELECT RAISE(ABORT, 'test failure'); END;",
            )
            .unwrap();
        }

        assert!(backend.delete_session_key_set(&keys).is_err());
        for key in keys {
            assert!(backend.session_exists(key), "{key} must be rolled back");
            assert_eq!(backend.load(key).len(), 1, "{key} messages must survive");
            assert_eq!(
                backend.list_session_prompts(key).unwrap().len(),
                1,
                "{key} prompt attachments must survive"
            );
        }
    }

    #[test]
    fn admitted_existing_append_rejects_recreated_row() {
        let tmp = TempDir::new().unwrap();
        let backend = std::sync::Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        let writer = SqliteSessionBackend::new(tmp.path()).unwrap();
        writer
            .append("rpc_alpha", &ChatMessage::user("original"))
            .unwrap();
        let admission = backend
            .clone()
            .admit_existing_append(
                &["missing", "rpc_alpha"],
                crate::session_backend::AppendKeyLookup::Addressed,
            )
            .unwrap()
            .unwrap();
        assert_eq!(admission.key(), "rpc_alpha");
        let authorize = |_: Option<&str>| -> std::io::Result<
            Box<dyn crate::session_backend::SessionEffectGuard>,
        > { Ok(Box::new(())) };
        assert!(writer.delete_session("rpc_alpha").unwrap());
        assert_eq!(
            admission
                .append(
                    &ChatMessage::user("late"),
                    &authorize,
                    false,
                    &mut || panic!("unexpected commit")
                )
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
        writer
            .append("rpc_alpha", &ChatMessage::user("successor"))
            .unwrap();
        assert_eq!(
            admission
                .append(
                    &ChatMessage::user("late"),
                    &authorize,
                    false,
                    &mut || panic!("unexpected commit")
                )
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
        let fresh = backend
            .admit_existing_append(
                &["rpc_alpha"],
                crate::session_backend::AppendKeyLookup::Addressed,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            fresh
                .append(&ChatMessage::user("fresh"), &authorize, true, &mut || {})
                .unwrap(),
            Some(2)
        );
        assert_eq!(
            writer
                .load("rpc_alpha")
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>(),
            ["successor", "fresh"]
        );
    }

    #[test]
    fn admitted_deletion_try_reservation_does_not_wait_on_another_writer() {
        let tmp = TempDir::new().unwrap();
        let backend = std::sync::Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        backend
            .append("rpc_alpha", &ChatMessage::user("predecessor"))
            .unwrap();
        let authorize = |_: &[SessionDeletionCandidate]| -> std::io::Result<
            Box<dyn crate::session_backend::SessionEffectGuard>,
        > { Ok(Box::new(())) };
        let admission = backend
            .clone()
            .admit_session_deletion(&["rpc_alpha"], &authorize)
            .unwrap();
        let other = Connection::open(SqliteSessionBackend::db_path(tmp.path())).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let error = admission
            .try_with_current(&authorize, &mut || panic!("effect must not run"))
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        assert_eq!(
            admission.try_delete(&authorize).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        other.execute_batch("ROLLBACK").unwrap();
        admission
            .try_with_current(&authorize, &mut || Ok(()))
            .unwrap();
        assert!(backend.session_exists("rpc_alpha"));
    }

    #[test]
    fn admitted_absence_checks_new_unowned_row_as_present() {
        let tmp = TempDir::new().unwrap();
        let backend = std::sync::Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        let authorize = |candidates: &[SessionDeletionCandidate]| -> std::io::Result<
            Box<dyn crate::session_backend::SessionEffectGuard>,
        > {
            if candidates
                .iter()
                .all(|candidate| candidate.principal.as_deref() == Some("alice"))
            {
                Ok(Box::new(()))
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "denied",
                ))
            }
        };
        let admission = backend
            .clone()
            .admit_session_deletion(&["rpc_alpha"], &authorize)
            .unwrap();
        assert!(!admission.delete(&authorize).unwrap());
        backend
            .append("rpc_alpha", &ChatMessage::user("unowned successor"))
            .unwrap();
        assert_eq!(
            admission
                .with_current(&authorize, &mut || panic!("must not signal"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            admission.delete(&authorize).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert!(backend.session_exists("rpc_alpha"));
    }

    #[test]
    fn admitted_deletion_rechecks_foreign_owner_before_ambiguity() {
        let tmp = TempDir::new().unwrap();
        let backend = std::sync::Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        backend
            .append("rpc_alpha", &ChatMessage::user("owned"))
            .unwrap();
        backend.set_session_principal("rpc_alpha", "alice").unwrap();
        let authorize = |owners: &[SessionDeletionCandidate]| -> std::io::Result<
            Box<dyn crate::session_backend::SessionEffectGuard>,
        > {
            if owners
                .iter()
                .all(|owner| owner.principal.as_deref() == Some("alice"))
            {
                Ok(Box::new(()))
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "denied",
                ))
            }
        };
        let admission = backend
            .clone()
            .admit_session_deletion(&["rpc_alpha", "gw_alpha"], &authorize)
            .unwrap();
        backend
            .append("gw_alpha", &ChatMessage::user("foreign"))
            .unwrap();
        backend.set_session_principal("gw_alpha", "bob").unwrap();
        assert_eq!(
            admission
                .with_current(&authorize, &mut || panic!("must not signal"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            admission.delete(&authorize).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert!(backend.session_exists("rpc_alpha"));
        assert!(backend.session_exists("gw_alpha"));
    }

    #[test]
    fn admitted_deletion_refuses_multiple_same_owner_rows_after_reopen() {
        let tmp = TempDir::new().unwrap();
        let backend = std::sync::Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        for key in ["rpc_alpha", "rpc_rpc_alpha"] {
            backend
                .append(key, &ChatMessage::user("preserved"))
                .unwrap();
            backend.set_session_principal(key, "user:alice").unwrap();
            backend
                .set_session_prompt(key, "task", "preserved prompt")
                .unwrap();
        }
        let authorize = |_: &[SessionDeletionCandidate]| -> std::io::Result<
            Box<dyn crate::session_backend::SessionEffectGuard>,
        > { Ok(Box::new(())) };
        assert!(
            backend
                .clone()
                .admit_session_deletion(&["rpc_alpha", "rpc_rpc_alpha"], &authorize)
                .is_err()
        );
        drop(backend);
        let reopened = SqliteSessionBackend::new(tmp.path()).unwrap();
        for key in ["rpc_alpha", "rpc_rpc_alpha"] {
            assert_eq!(reopened.load(key).len(), 1);
            assert_eq!(reopened.list_session_prompts(key).unwrap().len(), 1);
        }
    }

    #[test]
    fn admitted_deletion_refuses_reset_successor_and_new_candidate() {
        let tmp = TempDir::new().unwrap();
        let backend = std::sync::Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        let other = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend
            .append("rpc_alpha", &ChatMessage::user("original"))
            .unwrap();
        let authorize = |_: &[SessionDeletionCandidate]| -> std::io::Result<
            Box<dyn crate::session_backend::SessionEffectGuard>,
        > { Ok(Box::new(())) };
        let admitted = backend
            .clone()
            .admit_session_deletion(&["alpha", "rpc_alpha", "gw_alpha"], &authorize)
            .unwrap();
        other.reset_session("rpc_alpha").unwrap();
        other
            .append("rpc_alpha", &ChatMessage::user("successor"))
            .unwrap();
        other
            .set_session_prompt("rpc_alpha", "task", "new context")
            .unwrap();
        assert!(admitted.delete(&authorize).is_err());
        drop(admitted);
        drop(backend);
        drop(other);
        let reopened = std::sync::Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        assert_eq!(reopened.load("rpc_alpha")[0].content, "successor");
        assert_eq!(reopened.list_session_prompts("rpc_alpha").unwrap().len(), 1);
        let absent = reopened
            .clone()
            .admit_session_deletion(&["rpc_other"], &authorize)
            .unwrap();
        reopened
            .append("rpc_other", &ChatMessage::user("appeared later"))
            .unwrap();
        assert!(absent.delete(&authorize).is_err());
        assert_eq!(reopened.load("rpc_other").len(), 1);
    }

    #[test]
    fn authorized_alias_delete_rolls_back_and_resolves_authority_once() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let keys = ["guarded", "rpc_guarded", "gw_guarded"];
        for key in keys {
            backend.append(key, &ChatMessage::user("history")).unwrap();
            backend.set_session_principal(key, "user:alice").unwrap();
            backend.set_session_prompt(key, "task", "context").unwrap();
        }
        backend
            .conn
            .lock()
            .execute_batch(
                "CREATE TRIGGER reject_guarded_delete BEFORE DELETE ON session_metadata \
             WHEN OLD.session_key = 'gw_guarded' \
             BEGIN SELECT RAISE(ABORT, 'test failure'); END;",
            )
            .unwrap();
        let calls = std::cell::Cell::new(0);
        let authorize = |owner: Option<&str>| -> std::io::Result<
            Box<dyn crate::session_backend::SessionEffectGuard>,
        > {
            assert_eq!(owner, Some("user:alice"));
            calls.set(calls.get() + 1);
            Ok(Box::new(()))
        };
        assert!(
            backend
                .delete_session_key_set_authorized(&keys, Some("user:alice"), &authorize)
                .is_err()
        );
        assert_eq!(calls.get(), 1);
        for key in keys {
            assert_eq!(backend.load(key).len(), 1);
            assert_eq!(backend.list_session_prompts(key).unwrap().len(), 1);
        }
        backend
            .conn
            .lock()
            .execute_batch("DROP TRIGGER reject_guarded_delete")
            .unwrap();
        assert!(
            backend
                .delete_session_key_set_authorized(&keys, Some("user:alice"), &authorize)
                .unwrap()
        );
        assert_eq!(calls.get(), 2);
        for key in keys {
            assert!(!backend.session_exists(key));
            assert!(backend.list_session_prompts(key).unwrap().is_empty());
        }
    }

    #[test]
    fn guarded_prompt_effects_recheck_authority_after_connection_wait() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        for delete in [false, true] {
            let tmp = TempDir::new().unwrap();
            let backend = Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
            let keys = ["guarded", "rpc_guarded", "gw_guarded"];
            if delete {
                for key in keys {
                    backend.append(key, &ChatMessage::user("history")).unwrap();
                    backend.set_session_principal(key, "user:alice").unwrap();
                    backend.set_session_prompt(key, "task", "context").unwrap();
                }
            }
            let allowed = Arc::new(AtomicBool::new(true));
            let lock = backend.conn.lock();
            let worker_backend = Arc::clone(&backend);
            let worker_allowed = Arc::clone(&allowed);
            let (started, waiting) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                started.send(()).unwrap();
                let authorize = |owner: Option<&str>| -> std::io::Result<
                    Box<dyn crate::session_backend::SessionEffectGuard>,
                > {
                    assert_eq!(owner, delete.then_some("user:alice"));
                    assert!(!worker_allowed.load(Ordering::SeqCst));
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "revoked",
                    ))
                };
                if delete {
                    worker_backend
                        .delete_session_key_set_authorized(&keys, Some("user:alice"), &authorize)
                        .map(|_| ())
                } else {
                    worker_backend
                        .admit_session_prompt_owner_authorized("guarded", &authorize)
                        .map(|_| ())
                }
            });
            waiting.recv().unwrap();
            allowed.store(false, Ordering::SeqCst);
            drop(lock);
            assert_eq!(
                worker.join().unwrap().unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
            for key in keys {
                assert_eq!(backend.session_exists(key), delete);
                if delete {
                    assert_eq!(backend.load(key).len(), 1);
                    assert_eq!(backend.list_session_prompts(key).unwrap().len(), 1);
                }
            }
        }
    }

    #[test]
    fn owned_key_set_deletes_every_alias_and_its_prompts() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let keys = ["raw-owned", "rpc_raw-owned", "gw_raw-owned"];
        for key in keys {
            backend.append(key, &ChatMessage::user("hello")).unwrap();
            backend.set_session_principal(key, "user:alice").unwrap();
            backend.set_session_prompt(key, "task", "context").unwrap();
        }

        assert!(
            backend
                .delete_session_key_set_owned(&keys, "user:alice")
                .unwrap()
        );
        for key in keys {
            assert!(!backend.session_exists(key));
            assert!(backend.load(key).is_empty());
            assert!(backend.list_session_prompts(key).unwrap().is_empty());
        }
    }

    #[test]
    fn owned_key_set_refuses_a_foreign_or_ownerless_alias_without_partial_delete() {
        for other_owner in [Some("user:bob"), None] {
            let tmp = TempDir::new().unwrap();
            let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
            let keys = ["raw-owned", "rpc_raw-owned", "gw_raw-owned"];
            for key in keys {
                backend.append(key, &ChatMessage::user("hello")).unwrap();
                backend.set_session_prompt(key, "task", "context").unwrap();
                if key != keys[2] {
                    backend.set_session_principal(key, "user:alice").unwrap();
                } else if let Some(owner) = other_owner {
                    backend.set_session_principal(key, owner).unwrap();
                }
            }

            assert!(
                !backend
                    .delete_session_key_set_owned(&keys, "user:alice")
                    .unwrap()
            );
            for key in keys {
                assert!(backend.session_exists(key), "{key} must remain");
                assert_eq!(backend.load(key).len(), 1);
                assert_eq!(backend.list_session_prompts(key).unwrap().len(), 1);
            }
        }
    }

    #[test]
    fn owned_key_set_rolls_back_when_a_later_alias_fails() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let keys = ["raw-owned", "rpc_raw-owned", "gw_raw-owned"];
        for key in keys {
            backend.append(key, &ChatMessage::user("hello")).unwrap();
            backend.set_session_principal(key, "user:alice").unwrap();
            backend.set_session_prompt(key, "task", "context").unwrap();
        }
        {
            let conn = backend.conn.lock();
            conn.execute_batch(
                "CREATE TRIGGER reject_gateway_alias_delete BEFORE DELETE ON session_metadata \
                 WHEN OLD.session_key = 'gw_raw-owned' \
                 BEGIN SELECT RAISE(ABORT, 'test failure'); END;",
            )
            .unwrap();
        }

        assert!(
            backend
                .delete_session_key_set_owned(&keys, "user:alice")
                .is_err()
        );
        for key in keys {
            assert!(backend.session_exists(key), "{key} must be rolled back");
            assert_eq!(backend.load(key).len(), 1);
            assert_eq!(backend.list_session_prompts(key).unwrap().len(), 1);
        }
    }

    #[test]
    fn append_exchange_lands_whole_with_one_metadata_update() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("s1", &ChatMessage::user("hello")).unwrap();

        backend
            .append_exchange(
                "s1",
                &[
                    ChatMessage::user("[cron:job-1 reminder] Remind me"),
                    ChatMessage::assistant("Reminder sent."),
                ],
            )
            .unwrap();

        let loaded = backend.try_load("s1").unwrap();
        assert_eq!(loaded.len(), 3);
        assert_eq!(loaded[2].content, "Reminder sent.");
        let meta = backend.get_session_metadata("s1").unwrap();
        assert_eq!(meta.message_count, 3);
    }

    /// The case the owner has to survive: the insert succeeds and the
    /// metadata update that follows it fails. In one transaction the insert
    /// goes with it, so the transcript and its count are as before.
    #[test]
    fn append_exchange_whose_metadata_update_fails_leaves_nothing_behind() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("s1", &ChatMessage::user("hello")).unwrap();
        backend
            .conn
            .lock()
            .execute_batch(
                "CREATE TRIGGER metadata_update_fails AFTER UPDATE ON session_metadata                  BEGIN SELECT RAISE(ABORT, 'metadata update failed'); END;",
            )
            .unwrap();

        let result = backend.append_exchange(
            "s1",
            &[
                ChatMessage::user("[cron:job-1 reminder] Remind me"),
                ChatMessage::assistant("Reminder sent."),
            ],
        );
        assert!(result.is_err());
        let loaded = backend.try_load("s1").unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(backend.get_session_metadata("s1").unwrap().message_count, 1);
    }

    #[test]
    fn append_exchange_is_declared_atomic() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert!(backend.append_exchange_is_atomic());
    }

    #[test]
    fn try_load_reports_a_broken_store_instead_of_an_empty_one() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("s1", &ChatMessage::user("hello")).unwrap();
        backend
            .conn
            .lock()
            .execute_batch("DROP TABLE sessions;")
            .unwrap();

        assert!(backend.try_load("s1").is_err());
        assert!(backend.load("s1").is_empty());
    }

    #[test]
    fn remove_last_sqlite() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend.append("u", &ChatMessage::user("a")).unwrap();
        backend.append("u", &ChatMessage::user("b")).unwrap();

        assert!(backend.remove_last("u").unwrap());
        let msgs = backend.load("u");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content, "a");
    }

    #[test]
    fn remove_last_empty_sqlite() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert!(!backend.remove_last("nonexistent").unwrap());
    }

    #[test]
    fn list_sessions_sqlite() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend.append("a", &ChatMessage::user("hi")).unwrap();
        backend.append("b", &ChatMessage::user("hey")).unwrap();

        let sessions = backend.list_sessions();
        assert_eq!(sessions.len(), 2);
    }

    #[test]
    fn metadata_tracks_counts() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend.append("s1", &ChatMessage::user("a")).unwrap();
        backend.append("s1", &ChatMessage::user("b")).unwrap();
        backend.append("s1", &ChatMessage::user("c")).unwrap();

        let meta = backend.list_sessions_with_metadata();
        assert_eq!(meta.len(), 1);
        assert_eq!(meta[0].message_count, 3);
    }

    #[test]
    fn fts5_search_finds_content() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend
            .append(
                "code_chat",
                &ChatMessage::user("How do I parse JSON in Rust?"),
            )
            .unwrap();
        backend
            .append("weather", &ChatMessage::user("What's the weather today?"))
            .unwrap();

        let results = backend.search(&SessionQuery {
            keyword: Some("Rust".into()),
            limit: Some(10),
        });
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].key, "code_chat");
    }

    fn message_search(query: &str) -> SessionMessageQuery {
        SessionMessageQuery {
            query: query.to_string(),
            limit: 10,
            ..Default::default()
        }
    }

    #[test]
    fn search_messages_returns_message_level_hits() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.set_session_agent_alias("s1", "scout").unwrap();
        backend
            .append("s1", &ChatMessage::user("How do I parse JSON in Rust?"))
            .unwrap();
        backend
            .append("s1", &ChatMessage::assistant("Nothing relevant here."))
            .unwrap();
        backend
            .append("other", &ChatMessage::user("unrelated chatter"))
            .unwrap();

        let hits = backend
            .search_messages(&SessionMessageQuery {
                agent_alias: Some("scout".into()),
                ..message_search("parse JSON")
            })
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_key, "s1");
        assert_eq!(hits[0].role, "user");
        assert!(hits[0].snippet.contains("parse JSON"));
        assert!(hits[0].snippet.chars().count() <= 300);
        let row_id: i64 = backend
            .conn
            .lock()
            .query_row(
                "SELECT id FROM sessions WHERE session_key = 's1' AND role = 'user'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(hits[0].message_id, row_id);
    }

    #[test]
    fn search_messages_orders_newest_first() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.set_session_agent_alias("s1", "scout").unwrap();
        backend.set_session_agent_alias("s2", "scout").unwrap();
        backend
            .append("s1", &ChatMessage::user("needle oldest"))
            .unwrap();
        backend
            .append("s1", &ChatMessage::assistant("needle middle"))
            .unwrap();
        backend
            .append("s2", &ChatMessage::user("needle newest"))
            .unwrap();
        {
            let conn = backend.conn.lock();
            for (key, content, created_at) in [
                ("s1", "needle oldest", "2026-12-27T08:00:00+00:00"),
                ("s1", "needle middle", "2026-12-27T09:00:00+00:00"),
                ("s2", "needle newest", "2026-12-27T10:00:00+00:00"),
            ] {
                conn.execute(
                    "UPDATE sessions SET created_at = ?1 \
                     WHERE session_key = ?2 AND content = ?3",
                    params![created_at, key, content],
                )
                .unwrap();
            }
        }

        let hits = backend
            .search_messages(&SessionMessageQuery {
                agent_alias: Some("scout".into()),
                ..message_search("needle")
            })
            .unwrap();
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].session_key, "s2");
        assert_eq!(hits[1].session_key, "s1");
        assert_eq!(hits[1].role, "assistant");
        assert_eq!(hits[2].session_key, "s1");
        assert_eq!(hits[2].role, "user");
    }

    #[test]
    fn search_messages_clamps_limit() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        for index in 0..60 {
            backend
                .append("s1", &ChatMessage::user(format!("needle item {index}")))
                .unwrap();
        }

        let capped = backend
            .search_messages(&SessionMessageQuery {
                limit: 999,
                ..message_search("needle")
            })
            .unwrap();
        assert_eq!(capped.len(), SESSION_SEARCH_MAX_LIMIT);

        let floored = backend
            .search_messages(&SessionMessageQuery {
                limit: 0,
                ..message_search("needle")
            })
            .unwrap();
        assert_eq!(floored.len(), 1);
    }

    #[test]
    fn search_messages_filters_roles() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend
            .append("s1", &ChatMessage::user("needle from user"))
            .unwrap();
        backend
            .append("s1", &ChatMessage::assistant("needle from assistant"))
            .unwrap();
        backend
            .append("s1", &ChatMessage::tool("needle from tool"))
            .unwrap();

        let both = backend
            .search_messages(&SessionMessageQuery {
                roles: vec!["assistant".into(), "tool".into()],
                ..message_search("needle")
            })
            .unwrap();
        assert_eq!(both.len(), 2);
        assert!(both.iter().all(|hit| hit.role != "user"));
        assert!(both.iter().any(|hit| hit.role == "assistant"));
        assert!(both.iter().any(|hit| hit.role == "tool"));

        let assistant_only = backend
            .search_messages(&SessionMessageQuery {
                roles: vec!["assistant".into()],
                ..message_search("needle")
            })
            .unwrap();
        assert_eq!(assistant_only.len(), 1);
        assert_eq!(assistant_only[0].role, "assistant");
    }

    #[test]
    fn search_messages_scopes_to_agent_owner() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend
            .set_session_agent_alias("alice-session", "alice")
            .unwrap();
        backend
            .set_session_agent_alias("bob-session", "bob")
            .unwrap();
        backend
            .append("alice-session", &ChatMessage::user("shared needle alice"))
            .unwrap();
        backend
            .append("bob-session", &ChatMessage::user("shared needle bob"))
            .unwrap();
        backend
            .append("unowned", &ChatMessage::user("shared needle unowned"))
            .unwrap();

        let scoped = backend
            .search_messages(&SessionMessageQuery {
                agent_alias: Some("alice".into()),
                ..message_search("needle")
            })
            .unwrap();
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].session_key, "alice-session");

        let unscoped = backend.search_messages(&message_search("needle")).unwrap();
        assert_eq!(unscoped.len(), 3);
    }

    #[test]
    fn search_messages_filters_one_session() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend
            .append("first", &ChatMessage::user("needle in first"))
            .unwrap();
        backend
            .append("second", &ChatMessage::user("needle in second"))
            .unwrap();

        let hits = backend
            .search_messages(&SessionMessageQuery {
                session_key: Some("second".into()),
                ..message_search("needle")
            })
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_key, "second");
    }

    #[test]
    fn search_messages_falls_back_to_like_when_fts_table_is_missing() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.set_session_agent_alias("s1", "scout").unwrap();
        backend
            .append("s1", &ChatMessage::user("plain fallback needle in text"))
            .unwrap();
        backend
            .conn
            .lock()
            .execute_batch("DROP TABLE sessions_fts;")
            .unwrap();

        let hits = backend
            .search_messages(&SessionMessageQuery {
                agent_alias: Some("scout".into()),
                ..message_search("fallback needle")
            })
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_key, "s1");
        assert!(hits[0].snippet.contains("fallback needle"));
        assert!(hits[0].snippet.chars().count() <= 300);
    }

    #[test]
    fn search_messages_matches_message_content_not_session_key() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend
            .set_session_agent_alias("deployment", "scout")
            .unwrap();
        backend.set_session_agent_alias("notes", "scout").unwrap();
        backend
            .append("deployment", &ChatMessage::user("nothing about that word"))
            .unwrap();
        backend
            .append("notes", &ChatMessage::user("the deployment finished"))
            .unwrap();

        let hits = backend
            .search_messages(&SessionMessageQuery {
                agent_alias: Some("scout".into()),
                ..message_search("deployment")
            })
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_key, "notes");
        assert!(hits[0].snippet.contains("deployment"));
    }

    #[test]
    fn search_messages_propagates_errors_instead_of_returning_empty_hits() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend
            .append("s1", &ChatMessage::user("needle in text"))
            .unwrap();
        {
            let conn = backend.conn.lock();
            conn.execute("UPDATE sessions SET created_at = 'not-a-timestamp'", [])
                .unwrap();
            conn.execute_batch("DROP TABLE sessions_fts;").unwrap();
        }

        let result = backend.search_messages(&message_search("needle"));
        assert!(
            result.is_err(),
            "a fallback timestamp parse failure must surface as an error"
        );
    }

    #[test]
    fn search_fallback_scan_uses_created_at_index() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let conn = backend.conn.lock();
        let mut stmt = conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT id, session_key, role, content, created_at \
                 FROM sessions ORDER BY created_at DESC, id DESC LIMIT 10000",
            )
            .unwrap();
        let details: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .map(|result| result.unwrap())
            .collect();
        assert!(
            details
                .iter()
                .any(|detail| detail.contains("idx_sessions_created_at_id")),
            "fallback ordering must be index-backed: {details:?}"
        );
    }

    #[test]
    fn fts5_update_trigger_syncs_index() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend
            .append("chat", &ChatMessage::user("hello world"))
            .unwrap();

        // Verify initial content is searchable
        let results = backend.search(&SessionQuery {
            keyword: Some("hello".into()),
            limit: Some(10),
        });
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].key, "chat");

        // Directly update the session content (simulates update_last behavior)
        {
            let conn = backend.conn.lock();
            conn.execute(
                "UPDATE sessions SET content = ?1 WHERE session_key = ?2",
                params!["goodbye world", "chat"],
            )
            .unwrap();
        }

        // Old keyword should no longer match
        let results = backend.search(&SessionQuery {
            keyword: Some("hello".into()),
            limit: Some(10),
        });
        assert!(results.is_empty());

        // New keyword should match after UPDATE trigger syncs FTS index
        let results = backend.search(&SessionQuery {
            keyword: Some("goodbye".into()),
            limit: Some(10),
        });
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].key, "chat");
    }

    #[test]
    fn fts_index_tracks_public_mutations_and_reopening() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let hits = |backend: &SqliteSessionBackend, keyword: &str| {
            let mut keys: Vec<_> = backend
                .search(&SessionQuery {
                    keyword: Some(keyword.into()),
                    limit: Some(10),
                })
                .into_iter()
                .map(|session| session.key)
                .collect();
            keys.sort();
            keys
        };
        // MATCH counts index rowids without loading the external content row.
        // A stale entry can otherwise disappear from search when that row is gone.
        let indexed = |backend: &SqliteSessionBackend, keyword: &str| -> i64 {
            backend
                .conn
                .lock()
                .query_row(
                    "SELECT count(*) FROM sessions_fts WHERE sessions_fts MATCH ?1",
                    [format!("\"{keyword}\"")],
                    |row| row.get(0),
                )
                .unwrap()
        };
        backend
            .append("chat", &ChatMessage::user("originaltoken 中文🦀"))
            .unwrap();
        backend
            .append("control", &ChatMessage::user("originaltoken control"))
            .unwrap();
        assert_eq!(hits(&backend, "originaltoken"), ["chat", "control"]);
        assert_eq!(indexed(&backend, "originaltoken"), 2);

        assert!(
            backend
                .update_last("chat", &ChatMessage::assistant("replacementtoken e\u{301}"))
                .unwrap()
        );
        assert_eq!(hits(&backend, "originaltoken"), ["control"]);
        assert_eq!(hits(&backend, "replacementtoken"), ["chat"]);
        assert_eq!(indexed(&backend, "originaltoken"), 1);
        assert_eq!(indexed(&backend, "replacementtoken"), 1);
        drop(backend);

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert_eq!(hits(&backend, "originaltoken"), ["control"]);
        assert_eq!(hits(&backend, "replacementtoken"), ["chat"]);
        assert_eq!(indexed(&backend, "replacementtoken"), 1);
        assert!(backend.remove_last("chat").unwrap());
        assert!(hits(&backend, "replacementtoken").is_empty());
        assert_eq!(
            indexed(&backend, "replacementtoken"),
            0,
            "remove_last must remove the indexed rowid"
        );
        assert_eq!(hits(&backend, "originaltoken"), ["control"]);
        assert_eq!(indexed(&backend, "originaltoken"), 1);

        backend
            .append("chat", &ChatMessage::user("cleartoken 中文"))
            .unwrap();
        assert_eq!(hits(&backend, "cleartoken"), ["chat"]);
        assert_eq!(indexed(&backend, "cleartoken"), 1);
        assert_eq!(backend.clear_messages("chat").unwrap(), 1);
        assert!(hits(&backend, "cleartoken").is_empty());
        assert_eq!(
            indexed(&backend, "cleartoken"),
            0,
            "clear_messages must remove the indexed rowid"
        );
        assert_eq!(hits(&backend, "originaltoken"), ["control"]);
        assert_eq!(indexed(&backend, "originaltoken"), 1);
    }

    #[test]
    fn cleanup_stale_removes_old_sessions() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        // Insert a session with old timestamp
        {
            let conn = backend.conn.lock();
            let old_time = (Utc::now() - Duration::hours(100)).to_rfc3339();
            conn.execute(
                "INSERT INTO sessions (session_key, role, content, created_at) VALUES (?1, ?2, ?3, ?4)",
                params!["old_session", "user", "ancient", old_time],
            ).unwrap();
            conn.execute(
                "INSERT INTO session_metadata (session_key, created_at, last_activity, message_count) VALUES (?1, ?2, ?3, 1)",
                params!["old_session", old_time, old_time],
            ).unwrap();
        }

        backend
            .append("new_session", &ChatMessage::user("fresh"))
            .unwrap();
        backend
            .set_session_prompt("old_session", "task", "expired context")
            .unwrap();

        let cleaned = backend.cleanup_stale(48).unwrap(); // 48h TTL
        assert_eq!(cleaned, 1);

        let sessions = backend.list_sessions();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0], "new_session");
        let attachment_count: i64 = backend
            .conn
            .lock()
            .query_row("SELECT COUNT(*) FROM session_prompts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(attachment_count, 0);
    }

    #[test]
    fn clear_messages_removes_rows_keeps_metadata() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend.append("s1", &ChatMessage::user("hello")).unwrap();
        backend.append("s1", &ChatMessage::assistant("hi")).unwrap();
        backend.set_session_name("s1", "My Session").unwrap();

        let cleared = backend.clear_messages("s1").unwrap();
        assert_eq!(cleared, 2);
        assert!(backend.load("s1").is_empty());
        // Session still exists in metadata with name preserved
        let meta = backend.list_sessions_with_metadata();
        assert_eq!(meta.len(), 1);
        assert_eq!(meta[0].message_count, 0);
        assert_eq!(meta[0].name.as_deref(), Some("My Session"));
    }

    #[test]
    fn clear_messages_empty_returns_zero() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert_eq!(backend.clear_messages("nonexistent").unwrap(), 0);
    }

    #[test]
    fn clear_messages_does_not_affect_other_sessions() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend.append("s1", &ChatMessage::user("hello")).unwrap();
        backend.append("s2", &ChatMessage::user("world")).unwrap();

        backend.clear_messages("s1").unwrap();
        assert!(backend.load("s1").is_empty());
        assert_eq!(backend.load("s2").len(), 1);
    }

    #[test]
    fn clear_messages_then_append_works() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend.append("s1", &ChatMessage::user("old")).unwrap();
        backend.clear_messages("s1").unwrap();
        backend.append("s1", &ChatMessage::user("new")).unwrap();

        let messages = backend.load("s1");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "new");
        // Metadata count should reflect the new message
        let meta = backend.list_sessions_with_metadata();
        assert_eq!(meta[0].message_count, 1);
    }

    #[test]
    fn clear_messages_resets_trim_breadcrumb() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend.append("s1", &ChatMessage::user("hello")).unwrap();
        backend.set_session_trim_breadcrumb("s1", true).unwrap();
        assert_eq!(
            backend.get_session_trim_breadcrumb("s1").unwrap(),
            Some(true)
        );

        backend.clear_messages("s1").unwrap();

        // A reset session has no synthetic marker; the recorded flag must
        // not survive as a stale `true` for the next first message.
        assert_eq!(backend.get_session_trim_breadcrumb("s1").unwrap(), None);
    }

    #[test]
    fn clear_messages_resets_trim_breadcrumb_even_when_already_empty() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend.append("s1", &ChatMessage::user("hello")).unwrap();
        backend.set_session_trim_breadcrumb("s1", true).unwrap();
        backend.clear_messages("s1").unwrap();
        assert_eq!(backend.get_session_trim_breadcrumb("s1").unwrap(), None);

        // Clearing an already-empty session must not leave a stale flag
        // behind either.
        backend.set_session_trim_breadcrumb("s1", true).unwrap();
        assert_eq!(backend.clear_messages("s1").unwrap(), 0);
        assert_eq!(backend.get_session_trim_breadcrumb("s1").unwrap(), None);
    }

    #[test]
    fn delete_session_removes_all_data() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend.append("s1", &ChatMessage::user("hello")).unwrap();
        backend.append("s1", &ChatMessage::assistant("hi")).unwrap();
        backend.append("s2", &ChatMessage::user("other")).unwrap();

        assert!(backend.delete_session("s1").unwrap());
        assert!(backend.load("s1").is_empty());
        assert_eq!(backend.list_sessions().len(), 1);
        assert_eq!(backend.list_sessions()[0], "s2");
    }

    #[test]
    fn delete_session_returns_false_for_missing() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert!(!backend.delete_session("nonexistent").unwrap());
    }

    #[test]
    fn owned_delete_is_an_atomic_ownership_predicate() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("s1", &ChatMessage::user("hello")).unwrap();
        backend.set_session_principal("s1", "user:alice").unwrap();

        // The wrong owner deletes nothing and leaves the session intact.
        assert!(!backend.delete_session_owned("s1", "user:bob").unwrap());
        assert!(!backend.load("s1").is_empty());
        assert_eq!(
            backend
                .get_session_metadata("s1")
                .and_then(|m| m.principal_id),
            Some("user:alice".to_string())
        );

        // The owner's predicated delete removes the session and its rows.
        assert!(backend.delete_session_owned("s1", "user:alice").unwrap());
        assert!(backend.load("s1").is_empty());
        assert!(backend.get_session_metadata("s1").is_none());
    }

    #[test]
    fn owned_delete_refuses_null_owner_rows() {
        // A legacy row with no owner is not deletable through the owned
        // path: NULL never equals a principal id, so scoped principals
        // cannot destroy pre-principal sessions.
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("legacy", &ChatMessage::user("old")).unwrap();
        assert!(
            !backend
                .delete_session_owned("legacy", "user:alice")
                .unwrap()
        );
        assert!(!backend.load("legacy").is_empty());
    }

    #[test]
    fn session_exists_tracks_metadata_row() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        assert!(!backend.session_exists("ghost"));

        backend
            .append("ghost", &ChatMessage::user("first"))
            .unwrap();
        assert!(backend.session_exists("ghost"));

        assert!(backend.delete_session("ghost").unwrap());
        assert!(!backend.session_exists("ghost"));
    }

    /// `try_load` is the read that refuses to guess: a transcript that can't
    /// be read, or has a row that can't be decoded, is an error, never a
    /// shorter history.
    #[test]
    fn try_load_reports_an_unreadable_transcript() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("s", &ChatMessage::user("hello")).unwrap();
        backend.append("s", &ChatMessage::assistant("hi")).unwrap();
        assert_eq!(backend.try_load("s").unwrap().len(), 2);

        let db = Connection::open(tmp.path().join("sessions/sessions.db")).unwrap();
        db.execute(
            "UPDATE sessions SET content = CAST(x'ff' AS BLOB) WHERE content = 'hi'",
            [],
        )
        .unwrap();
        assert!(
            backend.try_load("s").is_err(),
            "an undecodable row must not read as a shorter transcript"
        );

        db.execute_batch("ALTER TABLE sessions RENAME TO sessions_unreadable;")
            .unwrap();
        assert!(
            backend.try_load("s").is_err(),
            "an unreadable transcript must not read as an empty one"
        );
    }

    #[test]
    fn migrate_from_jsonl_imports_and_renames() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();

        // Create a JSONL file
        let jsonl_path = sessions_dir.join("test_user.jsonl");
        std::fs::write(
            &jsonl_path,
            "{\"role\":\"user\",\"content\":\"hello\"}\n{\"role\":\"assistant\",\"content\":\"hi\"}\n",
        )
        .unwrap();

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let migrated = backend.migrate_from_jsonl(tmp.path()).unwrap();
        assert_eq!(migrated, 1);

        // JSONL should be renamed
        assert!(!jsonl_path.exists());
        assert!(sessions_dir.join("test_user.jsonl.migrated").exists());

        // Messages should be in SQLite
        let msgs = backend.load("test_user");
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].content, "hello");
    }

    #[test]
    fn migrate_from_jsonl_preserves_explicit_trim_breadcrumb() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();

        // A genuine user message that happens to equal the canonical
        // breadcrumb text, but was explicitly recorded as `false` in JSONL —
        // the case where an inferring migration would misclassify it.
        std::fs::write(
            sessions_dir.join("false_case.jsonl"),
            "{\"role\":\"user\",\"content\":\"[earlier turns omitted to fit the context window]\"}\n",
        )
        .unwrap();
        std::fs::write(sessions_dir.join("false_case.trim_breadcrumb"), b"0").unwrap();

        std::fs::write(
            sessions_dir.join("true_case.jsonl"),
            "{\"role\":\"user\",\"content\":\"hello\"}\n",
        )
        .unwrap();
        std::fs::write(sessions_dir.join("true_case.trim_breadcrumb"), b"1").unwrap();

        std::fs::write(
            sessions_dir.join("unrecorded_case.jsonl"),
            "{\"role\":\"user\",\"content\":\"hello\"}\n",
        )
        .unwrap();

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let migrated = backend.migrate_from_jsonl(tmp.path()).unwrap();
        assert_eq!(migrated, 3);

        assert_eq!(
            backend.get_session_trim_breadcrumb("false_case").unwrap(),
            Some(false),
            "an explicit false must survive the backend switch despite the text collision"
        );
        assert_eq!(
            backend.get_session_trim_breadcrumb("true_case").unwrap(),
            Some(true)
        );
        assert_eq!(
            backend
                .get_session_trim_breadcrumb("unrecorded_case")
                .unwrap(),
            None,
            "genuinely unrecorded legacy state must stay NULL, not become an inferred value"
        );
    }

    #[test]
    fn migrate_from_jsonl_rejects_a_corrupt_trim_breadcrumb_sidecar() {
        // The exact-byte sidecar contract (`SessionStore::get_trim_breadcrumb`)
        // must hold during a backend migration too: an empty, truncated, or
        // multi-byte sidecar is corruption, not a legitimate `false`, so
        // importing it as one would let the migrated session mark an
        // untrimmed transcript as trim-clean.
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::write(
            sessions_dir.join("corrupt_user.jsonl"),
            "{\"role\":\"user\",\"content\":\"hello\"}\n",
        )
        .unwrap();
        std::fs::write(sessions_dir.join("corrupt_user.trim_breadcrumb"), b"10").unwrap();

        let store = SessionStore::new(tmp.path()).unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        let error = backend.migrate_from_jsonl(tmp.path()).unwrap_err();
        assert!(
            format!("{error:#}").contains("corrupt trim breadcrumb sidecar"),
            "unexpected error: {error:#}"
        );

        // The import must fail before it commits any metadata: the source
        // JSONL is left in place (not renamed to `.migrated`) and the
        // session is not visible through the SQLite backend.
        assert!(sessions_dir.join("corrupt_user.jsonl").exists());
        assert!(!sessions_dir.join("corrupt_user.jsonl.migrated").exists());
        assert!(
            backend
                .get_session_trim_breadcrumb("corrupt_user")
                .unwrap()
                .is_none()
        );
        assert!(backend.load("corrupt_user").is_empty());
        store
            .append("corrupt_user", &ChatMessage::user("after failed migration"))
            .unwrap();
        assert_eq!(store.load("corrupt_user").len(), 2);
    }

    #[test]
    fn migrate_from_jsonl_preserves_cleared_and_whitespace_only_sessions() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        let store = SessionStore::new(tmp.path()).unwrap();
        store
            .append("cleared_user", &ChatMessage::user("before clear"))
            .unwrap();
        assert_eq!(store.clear_messages("cleared_user").unwrap(), 1);
        std::fs::write(
            sessions_dir.join("whitespace_user.jsonl"),
            " \n\t\n\u{2003}\n",
        )
        .unwrap();

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert_eq!(backend.migrate_from_jsonl(tmp.path()).unwrap(), 2);

        assert!(backend.load("cleared_user").is_empty());
        assert!(backend.load("whitespace_user").is_empty());
        let mut sessions = backend.list_sessions();
        sessions.sort();
        assert_eq!(sessions, vec!["cleared_user", "whitespace_user"]);
        for key in ["cleared_user", "whitespace_user"] {
            assert!(!sessions_dir.join(format!("{key}.jsonl")).exists());
            assert!(sessions_dir.join(format!("{key}.jsonl.migrated")).exists());
        }

        let conn = backend.conn.lock();
        let zero_count_metadata: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM session_metadata WHERE message_count = 0",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let receipt_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM jsonl_import_receipts", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(zero_count_metadata, 2);
        assert_eq!(receipt_count, 2);
    }

    #[test]
    fn migrate_from_jsonl_rejects_invalid_utf8_without_messages() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let jsonl_path = sessions_dir.join("invalid_utf8.jsonl");
        std::fs::write(&jsonl_path, [0xff, b'\n']).unwrap();

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let err = backend.migrate_from_jsonl(tmp.path()).unwrap_err();

        assert!(err.to_string().contains("no valid messages"));
        assert!(jsonl_path.exists());
        assert!(!sessions_dir.join("invalid_utf8.jsonl.importing").exists());
        assert!(!sessions_dir.join("invalid_utf8.jsonl.migrated").exists());
        assert!(backend.list_sessions().is_empty());
    }

    #[test]
    fn migrate_from_jsonl_retries_handoff_without_duplicate_rows() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let jsonl_path = sessions_dir.join("retry_user.jsonl");
        std::fs::write(
            &jsonl_path,
            "{\"role\":\"user\",\"content\":\"hello\"}\n{\"role\":\"assistant\",\"content\":\"hi\"}\n",
        )
        .unwrap();

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let err = backend
            .migrate_from_jsonl_with_archive(tmp.path(), |_, _, _| {
                bail!("injected archive failure")
            })
            .unwrap_err();

        assert!(format!("{err:#}").contains("injected archive failure"));
        assert!(!jsonl_path.exists());
        assert!(sessions_dir.join("retry_user.jsonl.importing").exists());
        assert_eq!(backend.load("retry_user").len(), 2);
        drop(backend);

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert_eq!(backend.migrate_from_jsonl(tmp.path()).unwrap(), 1);
        assert!(!jsonl_path.exists());
        assert!(sessions_dir.join("retry_user.jsonl.migrated").exists());
        assert_eq!(backend.load("retry_user").len(), 2);
    }

    #[test]
    fn migrate_from_jsonl_rejects_changed_source_after_committed_import() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let jsonl_path = sessions_dir.join("changed_user.jsonl");
        std::fs::write(&jsonl_path, "{\"role\":\"user\",\"content\":\"hello\"}\n").unwrap();

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend
            .migrate_from_jsonl_with_archive(tmp.path(), |_, _, _| {
                bail!("injected archive failure")
            })
            .unwrap_err();
        std::fs::write(
            sessions_dir.join("changed_user.jsonl.importing"),
            "{\"role\":\"user\",\"content\":\"hello\"}\n{\"role\":\"assistant\",\"content\":\"new\"}\n",
        )
        .unwrap();

        let err = backend.migrate_from_jsonl(tmp.path()).unwrap_err();
        assert!(err.to_string().contains("committed import receipt"));
        assert!(!jsonl_path.exists());
        assert_eq!(backend.load("changed_user").len(), 1);
    }

    #[test]
    fn migrate_from_jsonl_recovers_after_archive_link_crash() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::write(
            sessions_dir.join("linked_user.jsonl"),
            "{\"role\":\"user\",\"content\":\"hello\"}\n",
        )
        .unwrap();

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend
            .migrate_from_jsonl_with_archive(tmp.path(), |from, to, _| {
                std::fs::hard_link(from, to)?;
                bail!("injected crash after archive link")
            })
            .unwrap_err();
        assert!(sessions_dir.join("linked_user.jsonl.importing").exists());
        assert!(sessions_dir.join("linked_user.jsonl.migrated").exists());
        drop(backend);

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let retry_error = backend
            .migrate_from_jsonl_with_handlers(
                tmp.path(),
                |_, _| bail!("injected retry fingerprint failure"),
                SqliteSessionBackend::import_receipt,
                SqliteSessionBackend::archive_staged_jsonl,
            )
            .unwrap_err();
        assert!(format!("{retry_error:#}").contains("injected retry fingerprint failure"));
        assert!(!sessions_dir.join("linked_user.jsonl").exists());
        assert!(sessions_dir.join("linked_user.jsonl.importing").exists());
        assert!(sessions_dir.join("linked_user.jsonl.migrated").exists());

        assert_eq!(backend.migrate_from_jsonl(tmp.path()).unwrap(), 1);
        assert!(!sessions_dir.join("linked_user.jsonl.importing").exists());
        assert_eq!(backend.load("linked_user").len(), 1);
    }

    #[test]
    fn migrate_from_jsonl_rejects_receipt_for_different_session_key() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::write(
            sessions_dir.join("receipt_user.jsonl"),
            "{\"role\":\"user\",\"content\":\"hello\"}\n",
        )
        .unwrap();

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend
            .migrate_from_jsonl_with_archive(tmp.path(), |_, _, _| {
                bail!("injected archive failure")
            })
            .unwrap_err();
        backend
            .conn
            .lock()
            .execute(
                "UPDATE jsonl_import_receipts SET session_key = 'other' \
                 WHERE source_name = 'receipt_user.jsonl'",
                [],
            )
            .unwrap();

        let err = backend.migrate_from_jsonl(tmp.path()).unwrap_err();
        assert!(err.to_string().contains("committed import receipt"));
        assert!(sessions_dir.join("receipt_user.jsonl.importing").exists());
    }

    #[test]
    fn migrate_from_jsonl_rejects_receiptless_non_empty_session() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::write(
            sessions_dir.join("legacy_user.jsonl"),
            "{\"role\":\"user\",\"content\":\"hello\"}\n",
        )
        .unwrap();

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend
            .append("legacy_user", &ChatMessage::user("already imported"))
            .unwrap();
        let err = backend.migrate_from_jsonl(tmp.path()).unwrap_err();

        assert!(err.to_string().contains("receipt-less JSONL session"));
        assert!(sessions_dir.join("legacy_user.jsonl").exists());
        assert!(!sessions_dir.join("legacy_user.jsonl.importing").exists());
        assert_eq!(backend.load("legacy_user").len(), 1);
    }

    #[test]
    fn migrate_from_jsonl_rejects_receiptless_metadata_only_session() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::write(
            sessions_dir.join("legacy_user.jsonl"),
            "{\"role\":\"user\",\"content\":\"legacy\"}\n",
        )
        .unwrap();

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend
            .append("legacy_user", &ChatMessage::user("cleared"))
            .unwrap();
        backend
            .set_session_name("legacy_user", "Preserved name")
            .unwrap();
        assert_eq!(backend.clear_messages("legacy_user").unwrap(), 1);

        let err = backend.migrate_from_jsonl(tmp.path()).unwrap_err();

        assert!(err.to_string().contains("existing SQLite session state"));
        assert!(sessions_dir.join("legacy_user.jsonl").exists());
        assert!(!sessions_dir.join("legacy_user.jsonl.importing").exists());
        assert!(backend.load("legacy_user").is_empty());
        let metadata = backend.get_session_metadata("legacy_user").unwrap();
        assert_eq!(metadata.message_count, 0);
        assert_eq!(metadata.name.as_deref(), Some("Preserved name"));
    }

    #[test]
    fn migrate_from_jsonl_keeps_jsonl_inactive_after_partial_batch_failure() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::write(
            sessions_dir.join("a_import.jsonl"),
            "{\"role\":\"user\",\"content\":\"imported\"}\n",
        )
        .unwrap();
        std::fs::write(
            sessions_dir.join("b_collision.jsonl"),
            "{\"role\":\"user\",\"content\":\"legacy\"}\n",
        )
        .unwrap();

        let store = Arc::new(SessionStore::new(tmp.path()).unwrap());
        let backend = Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        backend
            .append("b_collision", &ChatMessage::user("existing"))
            .unwrap();

        let workspace = tmp.path().to_path_buf();
        let (archive_started_tx, archive_started_rx) = mpsc::channel();
        let (release_archive_tx, release_archive_rx) = mpsc::channel();
        let migration_backend = Arc::clone(&backend);
        let migration = std::thread::spawn(move || {
            migration_backend.migrate_from_jsonl_with_archive(&workspace, |from, to, expected| {
                archive_started_tx.send(()).unwrap();
                release_archive_rx.recv().unwrap();
                SqliteSessionBackend::archive_staged_jsonl(from, to, expected)
            })
        });

        archive_started_rx.recv().unwrap();
        let writer_store = Arc::clone(&store);
        let writer = std::thread::spawn(move || {
            writer_store.append("a_import", &ChatMessage::user("late JSONL write"))
        });
        release_archive_tx.send(()).unwrap();

        let migration_error = migration.join().unwrap().unwrap_err();
        assert!(
            migration_error
                .to_string()
                .contains("existing SQLite session state")
        );
        let writer_error = writer.join().unwrap().unwrap_err();
        assert!(
            writer_error
                .to_string()
                .contains("inactive after SQLite migration")
        );
        assert_eq!(backend.load("a_import").len(), 1);
        assert!(!sessions_dir.join("a_import.jsonl").exists());
        assert!(sessions_dir.join("a_import.jsonl.migrated").exists());

        drop(store);
        drop(backend);
        crate::session_store::forget_session_directory_migration_state_for_test(&sessions_dir)
            .unwrap();

        let reopened_store = SessionStore::new(tmp.path()).unwrap();
        let reopened_backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let retry_error = reopened_backend.migrate_from_jsonl(tmp.path()).unwrap_err();
        assert!(
            retry_error
                .to_string()
                .contains("existing SQLite session state")
        );
        let reopened_error = reopened_store
            .append("a_import", &ChatMessage::user("later"))
            .unwrap_err();
        assert!(
            reopened_error
                .to_string()
                .contains("inactive after SQLite migration")
        );
        assert!(sessions_dir.join("b_collision.jsonl").exists());
        assert!(!sessions_dir.join("b_collision.jsonl.importing").exists());
    }

    #[test]
    fn migrate_from_jsonl_skips_non_utf8_lines() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let mut source = b"{\"role\":\"user\",\"content\":\"hello\"}\n".to_vec();
        source.extend_from_slice(&[0xff, 0xfe, b'\n']);
        source.extend_from_slice(b"{\"role\":\"assistant\",\"content\":\"hi\"}\n");
        std::fs::write(sessions_dir.join("mixed_user.jsonl"), source).unwrap();

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert_eq!(backend.migrate_from_jsonl(tmp.path()).unwrap(), 1);
        assert_eq!(backend.load("mixed_user").len(), 2);
    }

    #[test]
    fn migrate_from_jsonl_restores_source_with_no_valid_messages() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let live_path = sessions_dir.join("empty_user.jsonl");
        std::fs::write(&live_path, b"not json\n\xff\n").unwrap();

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let err = backend.migrate_from_jsonl(tmp.path()).unwrap_err();
        assert!(err.to_string().contains("no valid messages"));
        assert!(live_path.exists());
        assert!(!sessions_dir.join("empty_user.jsonl.importing").exists());
    }

    #[test]
    fn migrate_from_jsonl_does_not_clobber_archive_created_during_handoff() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let migrated_path = sessions_dir.join("raced_user.jsonl.migrated");
        std::fs::write(
            sessions_dir.join("raced_user.jsonl"),
            "{\"role\":\"user\",\"content\":\"hello\"}\n",
        )
        .unwrap();

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let err = backend
            .migrate_from_jsonl_with_archive(tmp.path(), |from, to, expected| {
                std::fs::write(to, "concurrent archive")?;
                SqliteSessionBackend::archive_staged_jsonl(from, to, expected)
            })
            .unwrap_err();

        assert!(format!("{err:#}").contains("no-clobber JSONL archive"));
        assert_eq!(
            std::fs::read_to_string(migrated_path).unwrap(),
            "concurrent archive"
        );
        assert!(sessions_dir.join("raced_user.jsonl.importing").exists());
    }

    #[test]
    fn migrate_from_jsonl_blocks_jsonl_append_until_handoff_finishes() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(SessionStore::new(tmp.path()).unwrap());
        store
            .append("locked_user", &ChatMessage::user("before"))
            .unwrap();
        let backend = Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        let workspace = tmp.path().to_path_buf();
        let (archive_started_tx, archive_started_rx) = mpsc::channel();
        let (release_archive_tx, release_archive_rx) = mpsc::channel();
        let migration_backend = Arc::clone(&backend);
        let migration = std::thread::spawn(move || {
            migration_backend.migrate_from_jsonl_with_archive(&workspace, |from, to, expected| {
                archive_started_tx.send(()).unwrap();
                release_archive_rx.recv().unwrap();
                SqliteSessionBackend::archive_staged_jsonl(from, to, expected)
            })
        });

        archive_started_rx.recv().unwrap();
        let (append_done_tx, append_done_rx) = mpsc::channel();
        let append_store = Arc::clone(&store);
        let append = std::thread::spawn(move || {
            let result = append_store.append("locked_user", &ChatMessage::user("after"));
            append_done_tx.send(()).unwrap();
            result
        });
        assert!(
            append_done_rx
                .recv_timeout(StdDuration::from_millis(100))
                .is_err()
        );

        release_archive_tx.send(()).unwrap();
        assert_eq!(migration.join().unwrap().unwrap(), 1);
        let append_error = append.join().unwrap().unwrap_err();
        assert!(
            append_error
                .to_string()
                .contains("inactive after SQLite migration")
        );
        assert_eq!(backend.load("locked_user").len(), 1);
        assert!(store.load("locked_user").is_empty());
        assert!(!tmp.path().join("sessions/locked_user.jsonl").exists());

        let reopened_store = SessionStore::new(tmp.path()).unwrap();
        let error = reopened_store
            .append("locked_user", &ChatMessage::user("later"))
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("inactive after SQLite migration")
        );
    }

    #[test]
    fn session_store_restores_migration_fence_from_receipt_after_restart() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        let store = SessionStore::new(tmp.path()).unwrap();
        store
            .append("restart_user", &ChatMessage::user("before migration"))
            .unwrap();

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert_eq!(backend.migrate_from_jsonl(tmp.path()).unwrap(), 1);
        drop(store);
        drop(backend);
        crate::session_store::forget_session_directory_migration_state_for_test(&sessions_dir)
            .unwrap();

        let reopened_store = SessionStore::new(tmp.path()).unwrap();
        let error = reopened_store
            .append("restart_user", &ChatMessage::user("after restart"))
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("inactive after SQLite migration")
        );
        assert!(!sessions_dir.join("restart_user.jsonl").exists());

        let reopened_backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        reopened_backend
            .conn
            .lock()
            .execute("DELETE FROM jsonl_import_receipts", [])
            .unwrap();
        assert_eq!(reopened_backend.migrate_from_jsonl(tmp.path()).unwrap(), 0);
        let error = reopened_store
            .append("restart_user", &ChatMessage::user("after receipt removal"))
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("inactive after SQLite migration")
        );
    }

    #[test]
    fn session_store_fails_closed_when_migration_state_is_unreadable() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::write(sessions_dir.join("sessions.db"), "not a sqlite database").unwrap();

        let error = match SessionStore::new(tmp.path()) {
            Ok(_) => panic!("corrupt receipt state must reject JSONL construction"),
            Err(error) => error,
        };
        assert!(
            error
                .to_string()
                .contains("Failed to inspect durable JSONL migration state")
        );

        std::fs::remove_file(sessions_dir.join("sessions.db")).unwrap();
        let recovered_store = SessionStore::new(tmp.path()).unwrap();
        recovered_store
            .append("recovered", &ChatMessage::user("receipt-free"))
            .unwrap();
    }

    #[test]
    fn migrate_from_jsonl_rejects_existing_archive_before_import() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::write(
            sessions_dir.join("collision_user.jsonl"),
            "{\"role\":\"user\",\"content\":\"hello\"}\n",
        )
        .unwrap();
        std::fs::write(
            sessions_dir.join("collision_user.jsonl.migrated"),
            "prior archive",
        )
        .unwrap();

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let err = backend.migrate_from_jsonl(tmp.path()).unwrap_err();
        assert!(err.to_string().contains("Refusing to replace"));
        assert!(backend.load("collision_user").is_empty());
    }

    #[test]
    fn migrate_from_jsonl_rolls_back_messages_metadata_and_receipt_together() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::write(
            sessions_dir.join("rollback_user.jsonl"),
            "{\"role\":\"user\",\"content\":\"hello\"}\n{\"role\":\"assistant\",\"content\":\"fail\"}\n",
        )
        .unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        {
            let conn = backend.conn.lock();
            conn.execute_batch(
                "CREATE TRIGGER reject_assistant_import BEFORE INSERT ON sessions
                 WHEN NEW.role = 'assistant' BEGIN
                    SELECT RAISE(ABORT, 'injected import failure');
                 END;",
            )
            .unwrap();
        }

        let error = backend.migrate_from_jsonl(tmp.path()).unwrap_err();
        assert!(format!("{error:#}").contains("injected import failure"));
        assert!(backend.load("rollback_user").is_empty());
        let (metadata_count, receipt_count) = {
            let conn = backend.conn.lock();
            let metadata_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM session_metadata WHERE session_key = 'rollback_user'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let receipt_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM jsonl_import_receipts WHERE source_name = 'rollback_user.jsonl'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            (metadata_count, receipt_count)
        };
        assert_eq!(metadata_count, 0);
        assert_eq!(receipt_count, 0);
        assert!(sessions_dir.join("rollback_user.jsonl").exists());
        assert!(!sessions_dir.join("rollback_user.jsonl.importing").exists());

        store
            .append("rollback_user", &ChatMessage::user("after failure"))
            .unwrap();
        assert_eq!(store.load("rollback_user").len(), 3);
    }

    #[test]
    fn migrate_from_jsonl_restores_source_after_fingerprint_failure() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::write(
            sessions_dir.join("fingerprint_user.jsonl"),
            "{\"role\":\"user\",\"content\":\"before\"}\n",
        )
        .unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        let error = backend
            .migrate_from_jsonl_with_handlers(
                tmp.path(),
                |_, _| bail!("injected fingerprint failure"),
                SqliteSessionBackend::import_receipt,
                SqliteSessionBackend::archive_staged_jsonl,
            )
            .unwrap_err();

        assert!(format!("{error:#}").contains("injected fingerprint failure"));
        assert!(sessions_dir.join("fingerprint_user.jsonl").exists());
        assert!(
            !sessions_dir
                .join("fingerprint_user.jsonl.importing")
                .exists()
        );
        store
            .append("fingerprint_user", &ChatMessage::user("after failure"))
            .unwrap();
        assert_eq!(store.load("fingerprint_user").len(), 2);
    }

    #[test]
    fn migrate_from_jsonl_does_not_query_receipt_after_fingerprint_failure() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::write(
            sessions_dir.join("uncertain_user.jsonl"),
            "{\"role\":\"user\",\"content\":\"before\"}\n",
        )
        .unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        let error = backend
            .migrate_from_jsonl_with_handlers(
                tmp.path(),
                |_, _| bail!("injected fingerprint failure"),
                |_, _| panic!("receipt query must not run before an import transaction"),
                SqliteSessionBackend::archive_staged_jsonl,
            )
            .unwrap_err();

        let message = format!("{error:#}");
        assert!(message.contains("injected fingerprint failure"));
        assert!(sessions_dir.join("uncertain_user.jsonl").exists());
        assert!(!sessions_dir.join("uncertain_user.jsonl.importing").exists());
        store
            .append("uncertain_user", &ChatMessage::user("after failure"))
            .unwrap();
    }

    #[test]
    fn migrate_from_jsonl_temporarily_blocks_writer_until_receipt_inventory_recovers() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend
            .conn
            .lock()
            .execute("DROP TABLE jsonl_import_receipts", [])
            .unwrap();

        let error = backend.migrate_from_jsonl(tmp.path()).unwrap_err();
        assert!(format!("{error:#}").contains("Failed to inspect committed JSONL import receipts"));
        let append_error = store
            .append("uncertain_user", &ChatMessage::user("after failure"))
            .unwrap_err();
        assert!(
            append_error
                .to_string()
                .contains("inactive after SQLite migration")
        );

        backend
            .conn
            .lock()
            .execute_batch(
                "CREATE TABLE jsonl_import_receipts (
                    source_name  TEXT PRIMARY KEY,
                    session_key  TEXT NOT NULL,
                    source_hash  TEXT NOT NULL,
                    source_len   INTEGER NOT NULL,
                    imported_at  TEXT NOT NULL
                );",
            )
            .unwrap();
        assert_eq!(backend.migrate_from_jsonl(tmp.path()).unwrap(), 0);
        store
            .append("uncertain_user", &ChatMessage::user("after repair"))
            .unwrap();
    }

    #[test]
    fn new_rejects_schema_index_name_collisions() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let conn = Connection::open(sessions_dir.join("sessions.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE idx_session_metadata_agent_alias (id INTEGER PRIMARY KEY);",
        )
        .unwrap();
        drop(conn);

        let err = SqliteSessionBackend::new(tmp.path())
            .err()
            .expect("index name collision must fail startup");
        assert!(err.to_string().contains("idx_session_metadata_agent_alias"));
    }

    /// A daemon's gateway, channels and RPC plane open the store together
    /// when it starts. On a fresh data dir every one of them must get a
    /// working store, not a lost `ALTER` race or a busy journal-mode switch.
    #[test]
    fn concurrent_first_openers_of_a_fresh_store_all_succeed() {
        const TRIALS: usize = 40;
        const OPENERS: usize = 4;
        for trial in 0..TRIALS {
            let tmp = TempDir::new().unwrap();
            let start = Arc::new(std::sync::Barrier::new(OPENERS));
            let openers: Vec<_> = (0..OPENERS)
                .map(|opener| {
                    let (dir, start) = (tmp.path().to_path_buf(), Arc::clone(&start));
                    std::thread::spawn(move || {
                        start.wait();
                        let backend = SqliteSessionBackend::new(&dir).map_err(|error| {
                            format!("trial {trial}, opener {opener}: {error:#}")
                        })?;
                        backend
                            .append(&format!("opener-{opener}"), &ChatMessage::user("hello"))
                            .map_err(|error| {
                                format!("trial {trial}, opener {opener} append: {error:#}")
                            })?;
                        backend
                            .set_session_prompt(&format!("opener-{opener}"), "task", "retained")
                            .map_err(|error| {
                                format!("trial {trial}, opener {opener} prompt: {error:#}")
                            })
                    })
                })
                .collect();
            for opener in openers {
                opener.join().unwrap().unwrap();
            }
            let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
            assert_eq!(backend.list_sessions().len(), OPENERS);
            // Each opener sees the complete schema, including prompt lifetime
            // binding, and reopening must retain all independently owned rows.
            for opener in 0..OPENERS {
                let owner = backend
                    .admit_session_prompt_owner(&format!("opener-{opener}"))
                    .unwrap();
                let prompts = backend.list_session_prompts_for_owner(&owner).unwrap();
                assert_eq!(prompts.len(), 1);
                assert_eq!(prompts[0].content, "retained");
            }
        }
    }

    #[test]
    fn authorized_append_and_rename_hold_authority_through_commit() {
        use std::cell::Cell;
        let tmp = tempfile::TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend
            .append("rpc_effect", &ChatMessage::user("before"))
            .unwrap();
        backend
            .set_session_principal("rpc_effect", "owner")
            .unwrap();
        let held = Cell::new(false);
        struct Lease<'a>(&'a Cell<bool>);
        impl Drop for Lease<'_> {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }
        let authorize = |owner: Option<&str>| -> std::io::Result<
            Box<dyn crate::session_backend::SessionEffectGuard + '_>,
        > {
            assert_eq!(owner, Some("owner"));
            held.set(true);
            Ok(Box::new(Lease(&held)))
        };
        let committed = Cell::new(false);
        let count = backend
            .append_authorized(
                "rpc_effect",
                &ChatMessage::assistant("after"),
                &authorize,
                &mut || {
                    assert!(held.get());
                    committed.set(true);
                },
            )
            .unwrap();
        assert_eq!(count, 2);
        assert!(committed.get());
        assert!(!held.get());
        backend
            .set_session_name_authorized("rpc_effect", "accepted", &authorize)
            .unwrap();
        assert_eq!(
            backend.get_session_name("rpc_effect").unwrap().as_deref(),
            Some("accepted")
        );
        assert!(!held.get());
        let deny = |_: Option<&str>| -> std::io::Result<Box<dyn crate::session_backend::SessionEffectGuard>> {
            Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "revoked"))
        };
        assert!(
            backend
                .append_authorized(
                    "rpc_effect",
                    &ChatMessage::assistant("denied"),
                    &deny,
                    &mut || panic!("denied append must not publish live effects")
                )
                .is_err()
        );
        assert!(
            backend
                .set_session_name_authorized("rpc_effect", "denied", &deny)
                .is_err()
        );
        assert_eq!(backend.load("rpc_effect").len(), 2);
        assert_eq!(
            backend.get_session_name("rpc_effect").unwrap().as_deref(),
            Some("accepted")
        );
        backend.delete_session("rpc_effect").unwrap();
        assert!(
            backend
                .append_authorized(
                    "rpc_effect",
                    &ChatMessage::assistant("recreated"),
                    &authorize,
                    &mut || panic!("deleted row must stay absent")
                )
                .is_err()
        );
        assert!(!backend.session_exists("rpc_effect"));
    }

    #[test]
    fn set_session_name_persists() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend.append("s1", &ChatMessage::user("hello")).unwrap();
        backend.set_session_name("s1", "My Session").unwrap();

        let meta = backend.list_sessions_with_metadata();
        assert_eq!(meta.len(), 1);
        assert_eq!(meta[0].name.as_deref(), Some("My Session"));
    }

    #[test]
    fn set_session_name_updates_existing() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend.append("s1", &ChatMessage::user("hello")).unwrap();
        backend.set_session_name("s1", "First").unwrap();
        backend.set_session_name("s1", "Second").unwrap();

        let meta = backend.list_sessions_with_metadata();
        assert_eq!(meta[0].name.as_deref(), Some("Second"));
    }

    #[test]
    fn sessions_without_name_return_none() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend.append("s1", &ChatMessage::user("hello")).unwrap();

        let meta = backend.list_sessions_with_metadata();
        assert_eq!(meta.len(), 1);
        assert!(meta[0].name.is_none());
    }

    // ── session state tests ─────────────────────────────────────────

    #[test]
    fn session_state_idle_to_running() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("s1", &ChatMessage::user("hello")).unwrap();

        backend
            .set_session_state("s1", "running", Some("turn-1"))
            .unwrap();
        let state = backend.get_session_state("s1").unwrap().unwrap();
        assert_eq!(state.state, "running");
        assert_eq!(state.turn_id.as_deref(), Some("turn-1"));
        assert!(state.turn_started_at.is_some());
    }

    #[test]
    fn session_state_running_to_idle() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("s1", &ChatMessage::user("hello")).unwrap();

        backend
            .set_session_state("s1", "running", Some("turn-1"))
            .unwrap();
        backend.set_session_state("s1", "idle", None).unwrap();

        let state = backend.get_session_state("s1").unwrap().unwrap();
        assert_eq!(state.state, "idle");
        assert!(state.turn_id.is_none());
        assert!(state.turn_started_at.is_none());
    }

    #[test]
    fn session_state_running_to_error() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("s1", &ChatMessage::user("hello")).unwrap();

        backend
            .set_session_state("s1", "running", Some("turn-1"))
            .unwrap();
        backend
            .set_session_state("s1", "error", Some("turn-1"))
            .unwrap();

        let state = backend.get_session_state("s1").unwrap().unwrap();
        assert_eq!(state.state, "error");
        assert_eq!(state.turn_id.as_deref(), Some("turn-1"));
    }

    #[test]
    fn stale_settlement_clears_only_the_observed_turn() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("s1", &ChatMessage::user("hello")).unwrap();
        backend
            .set_session_state("s1", "running", Some("turn-1"))
            .unwrap();

        assert_eq!(
            backend
                .settle_stale_session_state("s1", Some("turn-1"))
                .unwrap(),
            StaleSettlement::Settled
        );
        let settled = backend.get_session_state("s1").unwrap().unwrap();
        assert_eq!(settled.state, "idle");
        assert!(settled.turn_id.is_none());
        assert!(settled.turn_started_at.is_none());
    }

    #[test]
    fn stale_settlement_leaves_a_newer_turn_running() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("s1", &ChatMessage::user("hello")).unwrap();
        // A newer turn took the row after the caller observed `turn-1`.
        backend
            .set_session_state("s1", "running", Some("turn-2"))
            .unwrap();

        assert_eq!(
            backend
                .settle_stale_session_state("s1", Some("turn-1"))
                .unwrap(),
            StaleSettlement::Superseded
        );
        let stored = backend.get_session_state("s1").unwrap().unwrap();
        assert_eq!(stored.state, "running", "the newer turn keeps its row");
        assert_eq!(stored.turn_id.as_deref(), Some("turn-2"));
    }

    #[test]
    fn recovery_settles_running_turns_and_nothing_else() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        for key in ["abandoned", "finished", "failed"] {
            backend.append(key, &ChatMessage::user("hello")).unwrap();
            backend
                .append(key, &ChatMessage::assistant("half an answer"))
                .unwrap();
        }
        backend
            .set_session_state("abandoned", "running", Some("turn-a"))
            .unwrap();
        backend.set_session_state("finished", "idle", None).unwrap();
        backend
            .set_session_state("failed", "error", Some("turn-f"))
            .unwrap();

        assert_eq!(
            SqliteSessionBackend::recover_abandoned_turns_at(tmp.path()).unwrap(),
            1
        );

        let abandoned = backend.get_session_state("abandoned").unwrap().unwrap();
        assert_eq!(abandoned.state, "error");
        assert_eq!(abandoned.turn_id.as_deref(), Some("turn-a"));
        assert!(abandoned.turn_started_at.is_none());
        assert_eq!(backend.load("abandoned").len(), 2, "history is kept");
        assert_eq!(
            backend
                .get_session_state("finished")
                .unwrap()
                .unwrap()
                .state,
            "idle"
        );
        let failed = backend.get_session_state("failed").unwrap().unwrap();
        assert_eq!(failed.state, "error");
        assert_eq!(failed.turn_id.as_deref(), Some("turn-f"));
        assert!(backend.list_running_sessions().is_empty());
        assert_eq!(
            SqliteSessionBackend::recover_abandoned_turns_at(tmp.path()).unwrap(),
            0
        );
    }

    #[test]
    fn recovery_leaves_a_store_without_run_state_untouched() {
        let tmp = TempDir::new().unwrap();
        let db_path = SqliteSessionBackend::db_path(tmp.path());
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        // A store written before run state existed.
        Connection::open(&db_path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE session_metadata (
                    session_key TEXT PRIMARY KEY,
                    created_at TEXT NOT NULL,
                    last_activity TEXT NOT NULL,
                    message_count INTEGER NOT NULL DEFAULT 0,
                    name TEXT
                 );",
            )
            .unwrap();

        assert_eq!(
            SqliteSessionBackend::recover_abandoned_turns_at(tmp.path()).unwrap(),
            0
        );
        let columns: i64 = Connection::open(&db_path)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('session_metadata')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(columns, 5, "recovery must not migrate the store");
    }

    /// A store that cannot be examined is not the same as no store: the
    /// caller must hear about it.
    #[cfg(unix)]
    #[test]
    fn recovery_reports_a_store_it_cannot_examine() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::write(sessions_dir.join("sessions.db"), b"").unwrap();
        std::fs::set_permissions(&sessions_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads through any mode; the check cannot fail for it.
        let unreadable = std::fs::read_dir(&sessions_dir).is_err();

        let result = SqliteSessionBackend::recover_abandoned_turns_at(tmp.path());

        std::fs::set_permissions(&sessions_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        if unreadable {
            assert!(result.is_err(), "got {result:?}");
        }
    }

    #[test]
    fn opening_the_store_does_not_settle_running_turns() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("s1", &ChatMessage::user("hello")).unwrap();
        backend
            .set_session_state("s1", "running", Some("turn-1"))
            .unwrap();

        // A second handle on the same store, as every component that opens
        // it gets, while the first is still in use.
        let second = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert_eq!(second.list_running_sessions().len(), 1);
        drop(backend);
        let reopened = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert_eq!(
            reopened.get_session_state("s1").unwrap().unwrap().state,
            "running"
        );
    }

    #[test]
    fn list_running_sessions_returns_running_only() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend.append("s1", &ChatMessage::user("a")).unwrap();
        backend.append("s2", &ChatMessage::user("b")).unwrap();
        backend.append("s3", &ChatMessage::user("c")).unwrap();

        backend
            .set_session_state("s1", "running", Some("t1"))
            .unwrap();
        backend
            .set_session_state("s2", "running", Some("t2"))
            .unwrap();
        // s3 stays idle (default)

        let running = backend.list_running_sessions();
        assert_eq!(running.len(), 2);
        let keys: Vec<&str> = running.iter().map(|m| m.key.as_str()).collect();
        assert!(keys.contains(&"s1"));
        assert!(keys.contains(&"s2"));
    }

    #[test]
    fn list_stuck_sessions_detects_old_running() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("s1", &ChatMessage::user("a")).unwrap();

        // Manually set an old turn_started_at
        {
            let conn = backend.conn.lock();
            let old_time = (Utc::now() - Duration::seconds(600)).to_rfc3339();
            conn.execute(
                "UPDATE session_metadata SET state = 'running', turn_id = 'old', turn_started_at = ?1 WHERE session_key = 's1'",
                params![old_time],
            ).unwrap();
        }

        let stuck = backend.list_stuck_sessions(300); // 5 min threshold
        assert_eq!(stuck.len(), 1);
        assert_eq!(stuck[0].key, "s1");

        // Not stuck if threshold is longer
        let not_stuck = backend.list_stuck_sessions(900); // 15 min threshold
        assert_eq!(not_stuck.len(), 0);
    }

    #[test]
    fn get_session_state_nonexistent() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let state = backend.get_session_state("nonexistent").unwrap();
        assert!(state.is_none());
    }

    #[test]
    fn session_state_migration_preserves_data() {
        let tmp = TempDir::new().unwrap();
        // Create backend (runs migration)
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("s1", &ChatMessage::user("hello")).unwrap();

        // Re-open (migration should be idempotent)
        drop(backend);
        let backend2 = SqliteSessionBackend::new(tmp.path()).unwrap();
        let msgs = backend2.load("s1");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content, "hello");

        // State should default to idle
        let state = backend2.get_session_state("s1").unwrap().unwrap();
        assert_eq!(state.state, "idle");
    }

    #[test]
    fn schema_migration_repairs_individually_missing_state_columns() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let db_path = sessions_dir.join("sessions.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_metadata (
                session_key TEXT PRIMARY KEY,
                created_at TEXT NOT NULL,
                last_activity TEXT NOT NULL,
                message_count INTEGER NOT NULL DEFAULT 0,
                name TEXT,
                state TEXT NOT NULL DEFAULT 'idle'
            );",
        )
        .unwrap();
        drop(conn);

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        drop(backend);
        let conn = Connection::open(db_path).unwrap();
        for column in ["turn_id", "turn_started_at"] {
            let present: bool = conn
                .query_row(
                    "SELECT COUNT(*) > 0 FROM pragma_table_info('session_metadata') \
                     WHERE name = ?1",
                    params![column],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(present, "missing repaired column {column}");
        }
    }

    #[test]
    fn generated_title_never_replaces_a_name_or_an_earlier_title() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert!(backend.stores_generated_titles());

        // No row: nothing is created.
        assert!(
            !backend
                .set_generated_session_title("missing", "T", None)
                .unwrap()
        );
        assert!(!backend.session_exists("missing"));

        backend.append("s1", &ChatMessage::user("hello")).unwrap();
        let t1 = backend.transcript_token("s1");
        assert!(t1.is_some());
        assert!(!backend.set_generated_session_title("s1", "", t1).unwrap());
        assert!(
            backend
                .set_generated_session_title("s1", "First", t1)
                .unwrap()
        );
        assert!(
            !backend
                .set_generated_session_title("s1", "Second", t1)
                .unwrap()
        );
        let meta = backend.get_session_metadata("s1").unwrap();
        assert_eq!(meta.title.as_deref(), Some("First"));
        assert_eq!(meta.name, None);

        backend.append("s2", &ChatMessage::user("hello")).unwrap();
        backend.set_session_name("s2", "Named").unwrap();
        assert!(
            !backend
                .set_generated_session_title("s2", "Generated", backend.transcript_token("s2"))
                .unwrap()
        );
        let meta = backend.get_session_metadata("s2").unwrap();
        assert_eq!(meta.name.as_deref(), Some("Named"));
        assert_eq!(meta.title, None);
    }

    #[test]
    fn clearing_a_transcript_clears_its_generated_title_but_not_its_name() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("s1", &ChatMessage::user("hello")).unwrap();
        assert!(
            backend
                .set_generated_session_title("s1", "Old topic", backend.transcript_token("s1"))
                .unwrap()
        );
        backend.append("s2", &ChatMessage::user("hello")).unwrap();
        backend.set_session_name("s2", "Kept").unwrap();

        backend.clear_messages("s1").unwrap();
        backend.clear_messages("s2").unwrap();

        assert_eq!(backend.get_session_metadata("s1").unwrap().title, None);
        assert_eq!(
            backend.get_session_metadata("s2").unwrap().name.as_deref(),
            Some("Kept")
        );
        // The cleared session can be titled again.
        assert!(
            backend
                .set_generated_session_title("s1", "New topic", backend.transcript_token("s1"))
                .unwrap()
        );
    }

    #[test]
    fn a_generated_title_for_a_cleared_transcript_is_not_stored() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("s1", &ChatMessage::user("hello")).unwrap();
        backend.append("s2", &ChatMessage::user("hello")).unwrap();
        let requested = backend.transcript_token("s1");
        assert!(requested.is_some());

        // Appending and rewriting the transcript, as every turn does, keep it.
        backend.append("s1", &ChatMessage::assistant("hi")).unwrap();
        let turn = [ChatMessage::user("hello"), ChatMessage::assistant("hi")];
        assert!(
            backend
                .replace_conversation_state_if_exists("s1", &turn, false)
                .unwrap()
        );
        assert_eq!(backend.transcript_token("s1"), requested);

        // Clearing it replaces it, even when the next message follows at once.
        backend.clear_messages("s1").unwrap();
        backend.append("s1", &ChatMessage::user("new")).unwrap();
        assert_ne!(backend.transcript_token("s1"), requested);
        assert!(
            !backend
                .set_generated_session_title("s1", "Stale", requested)
                .unwrap()
        );
        assert_eq!(backend.get_session_metadata("s1").unwrap().title, None);
        assert!(
            backend
                .set_generated_session_title("s1", "Fresh", backend.transcript_token("s1"))
                .unwrap()
        );
        // Another session's reset does not change this one's token.
        let before = backend.transcript_token("s2");
        backend.clear_messages("s1").unwrap();
        assert_eq!(backend.transcript_token("s2"), before);
    }

    #[test]
    fn schema_migration_adds_the_transcript_generation_column() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let conn = Connection::open(sessions_dir.join("sessions.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_metadata (
                session_key TEXT PRIMARY KEY,
                created_at TEXT NOT NULL,
                last_activity TEXT NOT NULL,
                message_count INTEGER NOT NULL DEFAULT 0,
                name TEXT
            );
            INSERT INTO session_metadata VALUES
                ('legacy', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', 0, NULL);",
        )
        .unwrap();
        drop(conn);

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert_eq!(backend.transcript_token("legacy"), Some(0));
    }

    #[test]
    fn schema_migration_adds_the_title_column_to_a_legacy_database() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let conn = Connection::open(sessions_dir.join("sessions.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_metadata (
                session_key TEXT PRIMARY KEY,
                created_at TEXT NOT NULL,
                last_activity TEXT NOT NULL,
                message_count INTEGER NOT NULL DEFAULT 0,
                name TEXT
            );
            INSERT INTO session_metadata VALUES
                ('legacy', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', 0, 'Kept');",
        )
        .unwrap();
        drop(conn);

        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let meta = backend.get_session_metadata("legacy").unwrap();
        assert_eq!(meta.name.as_deref(), Some("Kept"));
        assert_eq!(meta.title, None);
        assert_eq!(
            backend.list_sessions_with_metadata()[0].title,
            None,
            "listing reads the added column"
        );
    }

    #[test]
    fn empty_name_clears_to_none() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend.append("s1", &ChatMessage::user("hello")).unwrap();
        backend.set_session_name("s1", "Named").unwrap();
        backend.set_session_name("s1", "").unwrap();

        let meta = backend.list_sessions_with_metadata();
        assert!(meta[0].name.is_none());
    }

    // ── get_session_metadata tests ─────────────────────────────────

    #[test]
    fn get_session_metadata_returns_full_metadata() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend.append("s1", &ChatMessage::user("hello")).unwrap();
        backend.append("s1", &ChatMessage::assistant("hi")).unwrap();
        backend.set_session_name("s1", "My Chat").unwrap();

        let meta = backend.get_session_metadata("s1").unwrap();
        assert_eq!(meta.key, "s1");
        assert_eq!(meta.name.as_deref(), Some("My Chat"));
        assert_eq!(meta.message_count, 2);
    }

    #[test]
    fn get_session_metadata_returns_none_for_missing() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert!(backend.get_session_metadata("nonexistent").is_none());
    }

    #[test]
    fn agent_alias_roundtrips_through_metadata() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend.append("s1", &ChatMessage::user("hello")).unwrap();
        backend.set_session_agent_alias("s1", "scout").unwrap();

        let meta = backend.get_session_metadata("s1").unwrap();
        assert_eq!(meta.agent_alias.as_deref(), Some("scout"));

        let listed = backend.list_sessions_with_metadata();
        let row = listed.iter().find(|m| m.key == "s1").unwrap();
        assert_eq!(row.agent_alias.as_deref(), Some("scout"));

        // Standalone getter also works.
        let alias = backend.get_session_agent_alias("s1").unwrap();
        assert_eq!(alias.as_deref(), Some("scout"));
    }

    #[test]
    fn rename_agent_attribution_repoints_only_matching_sessions() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("s1", &ChatMessage::user("hi")).unwrap();
        backend.set_session_agent_alias("s1", "scout").unwrap();
        backend.append("s2", &ChatMessage::user("yo")).unwrap();
        backend.set_session_agent_alias("s2", "other").unwrap();

        // Rename scout → ranger: the conversation history is kept and its
        // attribution follows the renamed agent (contrast clear, which NULLs it).
        let n = backend.rename_agent_attribution("scout", "ranger").unwrap();
        assert_eq!(n, 1);
        assert_eq!(
            backend.get_session_agent_alias("s1").unwrap().as_deref(),
            Some("ranger")
        );
        // unrelated session untouched
        assert_eq!(
            backend.get_session_agent_alias("s2").unwrap().as_deref(),
            Some("other")
        );
        // unknown source → 0
        assert_eq!(backend.rename_agent_attribution("ghost", "x").unwrap(), 0);
    }

    #[test]
    fn agent_alias_set_before_any_append_upserts_metadata() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        // No prior append — metadata row does not exist yet. UPSERT
        // path must still record the alias so the WS handshake can
        // attribute the session before the first user message lands.
        backend.set_session_agent_alias("s1", "scout").unwrap();

        let alias = backend.get_session_agent_alias("s1").unwrap();
        assert_eq!(alias.as_deref(), Some("scout"));
    }

    #[test]
    fn session_context_roundtrips_channel_room_sender() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend.append("s1", &ChatMessage::user("hello")).unwrap();
        backend
            .set_session_context(
                "s1",
                SessionContext {
                    channel_id: Some("discord.clamps"),
                    room_id: Some("1234567890"),
                    sender_id: Some("@user:matrix"),
                },
            )
            .unwrap();

        let meta = backend.get_session_metadata("s1").unwrap();
        assert_eq!(meta.channel_id.as_deref(), Some("discord.clamps"));
        assert_eq!(meta.room_id.as_deref(), Some("1234567890"));
        assert_eq!(meta.sender_id.as_deref(), Some("@user:matrix"));

        // Second call with partial context must NOT clear the columns
        // already filled in — set_session_context is additive.
        backend
            .set_session_context(
                "s1",
                SessionContext {
                    channel_id: None,
                    room_id: Some("1234567890"),
                    sender_id: None,
                },
            )
            .unwrap();
        let meta = backend.get_session_metadata("s1").unwrap();
        assert_eq!(meta.channel_id.as_deref(), Some("discord.clamps"));
        assert_eq!(meta.sender_id.as_deref(), Some("@user:matrix"));
    }

    #[test]
    fn session_context_creates_metadata_row_before_first_append() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend
            .set_session_context(
                "s1",
                SessionContext {
                    channel_id: Some("telegram.production"),
                    room_id: None,
                    sender_id: Some("@alice"),
                },
            )
            .unwrap();

        let meta = backend.get_session_metadata("s1").unwrap();
        assert_eq!(meta.channel_id.as_deref(), Some("telegram.production"));
        assert_eq!(meta.sender_id.as_deref(), Some("@alice"));
        assert!(meta.room_id.is_none());
    }

    #[test]
    fn get_session_metadata_matches_list() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend.append("s1", &ChatMessage::user("a")).unwrap();
        backend.append("s1", &ChatMessage::user("b")).unwrap();
        backend.append("s2", &ChatMessage::user("c")).unwrap();

        let single = backend.get_session_metadata("s1").unwrap();
        let all = backend.list_sessions_with_metadata();
        let from_list = all.iter().find(|m| m.key == "s1").unwrap();

        assert_eq!(single.message_count, from_list.message_count);
        assert_eq!(single.name, from_list.name);
        assert_eq!(single.created_at, from_list.created_at);
        assert_eq!(single.last_activity, from_list.last_activity);
    }

    #[test]
    fn replace_conversation_state_if_exists_is_a_no_op_once_deletion_wins() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend.append("gone", &ChatMessage::user("turn")).unwrap();
        assert!(backend.delete_session("gone").unwrap());

        // Deterministic delete-versus-completion ordering: the deleter
        // commits first, then the post-turn write arrives. It must become a
        // no-op and must not recreate the metadata row the delete removed
        // (the plain replace's breadcrumb upsert would INSERT one).
        let written = backend
            .replace_conversation_state_if_exists("gone", &[ChatMessage::user("late turn")], false)
            .unwrap();
        assert!(
            !written,
            "post-turn write must be a no-op once deletion wins"
        );
        assert!(!backend.session_exists("gone"));
        assert!(backend.load("gone").is_empty());

        // The live path still writes transcript and flag together.
        backend.append("live", &ChatMessage::user("turn")).unwrap();
        let written = backend
            .replace_conversation_state_if_exists("live", &[ChatMessage::user("new")], true)
            .unwrap();
        assert!(written);
        assert_eq!(backend.load("live").len(), 1);
        assert_eq!(
            backend.get_session_trim_breadcrumb("live").unwrap(),
            Some(true)
        );
    }

    #[test]
    fn claim_ownership_first_caller_wins_then_conflict() {
        use crate::session_backend::ClaimOutcome;
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let key = "claim_race";

        assert_eq!(
            backend.claim_session_agent_alias(key, "alice").unwrap(),
            ClaimOutcome::Claimed
        );
        assert_eq!(
            backend.claim_session_agent_alias(key, "alice").unwrap(),
            ClaimOutcome::Claimed
        );
        assert_eq!(
            backend.claim_session_agent_alias(key, "bob").unwrap(),
            ClaimOutcome::Conflict("alice".to_string())
        );
        assert_eq!(
            backend.get_session_agent_alias(key).unwrap(),
            Some("alice".to_string())
        );
    }

    #[test]
    fn replace_conversation_state_is_atomic() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        backend
            .append("s1", &ChatMessage::user("pre-replace turn"))
            .unwrap();
        backend.set_session_trim_breadcrumb("s1", false).unwrap();

        // A trigger that fails the breadcrumb half of the write, so the call
        // has to roll back the transcript half too if it is truly one
        // transaction rather than two committed statements.
        {
            let conn = backend.conn.lock();
            conn.execute_batch(
                "CREATE TRIGGER poison_trim_breadcrumb
                 BEFORE UPDATE OF trim_breadcrumb ON session_metadata
                 WHEN NEW.session_key = 's1'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated breadcrumb write failure');
                 END;",
            )
            .unwrap();
        }

        let result = backend.replace_conversation_state(
            "s1",
            &[ChatMessage::user(
                "replacement turn that must not land alone",
            )],
            true,
        );
        assert!(result.is_err(), "the poisoned trigger must fail the call");

        // The transcript half must have rolled back with the breadcrumb
        // half, not landed as a new transcript paired with the old flag.
        let messages = backend.load("s1");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "pre-replace turn");
        assert_eq!(
            backend.get_session_trim_breadcrumb("s1").unwrap(),
            Some(false)
        );
    }

    #[test]
    fn claim_ownership_does_not_overwrite_existing_owner() {
        use crate::session_backend::ClaimOutcome;
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let key = "owned";

        // Pre-existing owner recorded via the plain setter.
        backend.set_session_agent_alias(key, "alice").unwrap();
        // A different alias claiming must conflict, not overwrite.
        assert_eq!(
            backend.claim_session_agent_alias(key, "mallory").unwrap(),
            ClaimOutcome::Conflict("alice".to_string())
        );
        assert_eq!(
            backend.get_session_agent_alias(key).unwrap(),
            Some("alice".to_string())
        );
    }

    #[test]
    fn claim_ownership_concurrent_only_one_wins() {
        use crate::session_backend::ClaimOutcome;
        use std::sync::Arc;
        // Mirror of the JSONL concurrent single-winner test: 8 threads race to
        // claim the same unowned session through the shared connection lock;
        // exactly one must win (Claimed) and the rest must Conflict.
        let tmp = TempDir::new().unwrap();
        let backend = Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        let key = "concurrent_claim";

        let mut handles = Vec::new();
        for i in 0..8 {
            let backend = Arc::clone(&backend);
            let alias = format!("agent{i}");
            handles.push(std::thread::spawn(move || {
                backend.claim_session_agent_alias(key, &alias).unwrap()
            }));
        }
        let outcomes: Vec<ClaimOutcome> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let claimed = outcomes
            .iter()
            .filter(|o| matches!(o, ClaimOutcome::Claimed))
            .count();
        assert_eq!(claimed, 1, "exactly one concurrent claim must win");
        assert_eq!(outcomes.len(), 8);
        // The stored owner must be one of the racing aliases, and stable.
        let owner = backend.get_session_agent_alias(key).unwrap();
        assert!(owner.is_some(), "a winner must have recorded ownership");
    }

    #[test]
    fn claim_cross_connection_only_one_wins() {
        use crate::session_backend::ClaimOutcome;
        let tmp = TempDir::new().unwrap();

        let backend_a = SqliteSessionBackend::new(tmp.path()).unwrap();
        let backend_b = SqliteSessionBackend::new(tmp.path()).unwrap();

        // Pre-create the session so it already carries transcript history.
        backend_a
            .append("gw_test", &ChatMessage::user("hello"))
            .unwrap();

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let b1 = barrier.clone();
        let jh_a = std::thread::spawn(move || {
            b1.wait();
            backend_a
                .claim_session_agent_alias("gw_test", "alice")
                .unwrap()
        });
        let jh_b = std::thread::spawn(move || {
            barrier.wait();
            backend_b
                .claim_session_agent_alias("gw_test", "bob")
                .unwrap()
        });

        let ra = jh_a.join().unwrap();
        let rb = jh_b.join().unwrap();

        // Both claimants must see NeedsMigration: the session has no
        // recorded owner but already carries transcript history, so
        // ordinary claim refuses. Cross-agent adoption through `claim` is
        // no longer reachable.
        let needs_migration = matches!(ra, ClaimOutcome::NeedsMigration) as u8
            + matches!(rb, ClaimOutcome::NeedsMigration) as u8;
        assert_eq!(
            needs_migration, 2,
            "both racing claimants must see NeedsMigration for an ownerless non-empty session"
        );
    }

    #[test]
    fn claim_non_empty_ownerless_returns_needs_migration() {
        // Regression: ordinary claim on a session with no recorded owner but
        // existing transcript history must NOT silently adopt — the first
        // claimant would otherwise read another agent's history.
        use crate::session_backend::ClaimOutcome;
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let key = "legacy_unowned";

        // Pre-populate the session with messages from "another agent" but
        // never set an owner.
        backend
            .append(key, &ChatMessage::user("historical message 1"))
            .unwrap();
        backend
            .append(key, &ChatMessage::user("historical message 2"))
            .unwrap();

        // The session must remain ownerless so claim sees the pre-history.
        assert_eq!(
            backend.get_session_agent_alias(key).unwrap(),
            None,
            "fixture: session must start ownerless"
        );

        // Ordinary claim must refuse, not silently adopt.
        assert_eq!(
            backend.claim_session_agent_alias(key, "alice").unwrap(),
            ClaimOutcome::NeedsMigration,
        );

        // The session is still ownerless and the original transcript is
        // still there — the only path allowed to attach ownership is the
        // trusted migration CLI via `adopt_session_agent_alias`.
        assert_eq!(backend.get_session_agent_alias(key).unwrap(), None);
        let history = backend.load(key);
        assert_eq!(history.len(), 2, "transcript must not be deleted by claim");
    }

    #[test]
    fn claim_empty_unowned_returns_claimed() {
        // Counterpart to the needs-migration test: a brand-new, empty,
        // unowned session must still be claimable so the ordinary path
        // works for fresh keys.
        use crate::session_backend::ClaimOutcome;
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let key = "fresh_key";

        assert_eq!(
            backend.load(key).len(),
            0,
            "fixture: session must start empty"
        );
        assert_eq!(
            backend.claim_session_agent_alias(key, "alice").unwrap(),
            ClaimOutcome::Claimed,
        );
        assert_eq!(
            backend.get_session_agent_alias(key).unwrap(),
            Some("alice".to_string())
        );
    }

    #[test]
    fn claim_owned_session_with_history_returns_conflict_for_other_alias() {
        // A session that is already owned and has history must keep
        // refusing a different alias; the new NeedsMigration path is
        // strictly for the *ownerless + non-empty* combination.
        use crate::session_backend::ClaimOutcome;
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let key = "owned_with_history";

        backend
            .append(key, &ChatMessage::user("owned message"))
            .unwrap();
        backend.set_session_agent_alias(key, "alice").unwrap();

        assert_eq!(
            backend.claim_session_agent_alias(key, "bob").unwrap(),
            ClaimOutcome::Conflict("alice".to_string()),
        );
    }

    #[test]
    fn adopt_ownerless_nonempty_session_attaches_owner() {
        use crate::session_backend::AdoptOutcome;
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let key = "legacy_to_adopt";

        // A session with real history but no owner — the `NeedsMigration`
        // case that ordinary claim refuses.
        backend
            .append(key, &ChatMessage::user("historical"))
            .unwrap();
        assert_eq!(backend.get_session_agent_alias(key).unwrap(), None);

        // The migration CLI is the trusted path: adopt attaches the owner and
        // preserves the transcript.
        assert_eq!(
            backend.adopt_session_agent_alias(key, "alice").unwrap(),
            AdoptOutcome::Adopted
        );
        assert_eq!(
            backend.get_session_agent_alias(key).unwrap(),
            Some("alice".to_string())
        );
        assert_eq!(
            backend.load(key).len(),
            1,
            "transcript must be preserved by adopt"
        );
    }

    #[test]
    fn adopt_missing_session_returns_missing_not_ghost() {
        use crate::session_backend::AdoptOutcome;
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let key = "never_existed";

        // TOCTOU backstop: a session deleted between CLI preflight and adopt
        // resolves to `Missing` instead of a ghost metadata row.
        assert_eq!(
            backend.adopt_session_agent_alias(key, "alice").unwrap(),
            AdoptOutcome::Missing
        );
        assert_eq!(
            backend.get_session_agent_alias(key).unwrap(),
            None,
            "no ghost row"
        );
        assert_eq!(backend.load(key).len(), 0);
    }

    #[test]
    fn adopt_does_not_overwrite_existing_owner() {
        use crate::session_backend::AdoptOutcome;
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let key = "concurrently_claimed";

        // A concurrent transport claim (or any prior owner) recorded another
        // owner before the CLI reaches its adoption step. We seed the owner via
        // the plain setter: an ordinary `claim` cannot attach an owner to an
        // ownerless NONEMPTY session (it returns NeedsMigration — the exact
        // state `adopt` exists for), so the setter stands in for "a different
        // owner already exists" as the fixture.
        backend.set_session_agent_alias(key, "bob").unwrap();

        // The migration MUST NOT overwrite bob — this is the fix over the old
        // unconditional `set_session_agent_alias`.
        assert_eq!(
            backend.adopt_session_agent_alias(key, "alice").unwrap(),
            AdoptOutcome::Conflict("bob".to_string())
        );
        assert_eq!(
            backend.get_session_agent_alias(key).unwrap(),
            Some("bob".to_string())
        );
    }

    #[test]
    fn adopt_concurrent_only_one_wins() {
        use crate::session_backend::AdoptOutcome;
        let tmp = TempDir::new().unwrap();
        let backend = std::sync::Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        let key = "adopt_race";
        backend.append(key, &ChatMessage::user("seed")).unwrap();

        // Two migration attempts race to adopt the same ownerless session.
        // The atomic WHERE-guarded write must yield exactly one winner.
        let alice = std::sync::Arc::clone(&backend);
        let bob = std::sync::Arc::clone(&backend);
        let a = std::thread::spawn(move || alice.adopt_session_agent_alias(key, "alice").unwrap());
        let b = std::thread::spawn(move || bob.adopt_session_agent_alias(key, "bob").unwrap());
        let ra = a.join().unwrap();
        let rb = b.join().unwrap();

        let adopted = [&ra, &rb]
            .into_iter()
            .filter(|o| matches!(o, AdoptOutcome::Adopted))
            .count();
        assert_eq!(
            adopted, 1,
            "exactly one concurrent adoption must win: {ra:?} {rb:?}"
        );
        let owner = backend.get_session_agent_alias(key).unwrap();
        assert!(
            owner == Some("alice".to_string()) || owner == Some("bob".to_string()),
            "owner must be one of the racers: {owner:?}"
        );
    }

    #[test]
    fn claim_races_concurrent_first_append_stays_safe() {
        use crate::session_backend::ClaimOutcome;
        let tmp = TempDir::new().unwrap();
        // A claim on one live store racing the first append on another
        // independent connection. If the append lands between the claim's
        // history probe and its owned write, the guarded WHERE must fall
        // through to NeedsMigration instead of silently Claimed (which would
        // let the claimant read another party's first message as its own).
        for round in 0..40 {
            let backend_a = SqliteSessionBackend::new(tmp.path()).unwrap();
            let backend_b = SqliteSessionBackend::new(tmp.path()).unwrap();
            let key = format!("race_claim{round}");
            std::thread::scope(|s| {
                let a = s.spawn(|| backend_a.claim_session_agent_alias(&key, "alice").unwrap());
                let b = s.spawn(|| {
                    backend_b
                        .append(&key, &ChatMessage::user("first message"))
                        .unwrap()
                });
                let ra = a.join().unwrap();
                b.join().unwrap();
                let backend_c = SqliteSessionBackend::new(tmp.path()).unwrap();
                match ra {
                    ClaimOutcome::Claimed => {
                        assert_eq!(
                            backend_c.get_session_agent_alias(&key).unwrap(),
                            Some("alice".to_string())
                        );
                    }
                    ClaimOutcome::NeedsMigration => {
                        assert_eq!(backend_c.get_session_agent_alias(&key).unwrap(), None);
                    }
                    other => panic!("unexpected claim outcome: {other:?}"),
                }
            });
        }
    }

    #[test]
    fn adopt_races_concurrent_delete_returns_missing() {
        use crate::session_backend::AdoptOutcome;
        let tmp = TempDir::new().unwrap();
        // Adoption on one connection racing a delete on another. If the delete
        // lands first, adoption must resolve to Missing and must NOT ghost a
        // metadata row for a key that now holds nothing.
        for round in 0..40 {
            let backend_a = SqliteSessionBackend::new(tmp.path()).unwrap();
            let backend_b = SqliteSessionBackend::new(tmp.path()).unwrap();
            let key = format!("race_adopt{round}");
            backend_a.append(&key, &ChatMessage::user("seed")).unwrap();
            std::thread::scope(|s| {
                let a = s.spawn(|| backend_a.adopt_session_agent_alias(&key, "alice").unwrap());
                let b = s.spawn(|| backend_b.delete_session(&key).unwrap());
                let ra = a.join().unwrap();
                b.join().unwrap();
                let backend_c = SqliteSessionBackend::new(tmp.path()).unwrap();
                match ra {
                    AdoptOutcome::Adopted => {
                        // The adopted owner is either recorded as alice, or the
                        // concurrent delete removed the empty row afterwards —
                        // both legitimate. It must never surface a third party.
                        let owner = backend_c.get_session_agent_alias(&key).unwrap();
                        if let Some(o) = owner {
                            assert_eq!(o, "alice", "no third-party owner");
                        } else {
                            // Owner gone implies the row/transcript vanished too.
                            assert!(
                                backend_c.load(&key).is_empty(),
                                "no ghost transcript without an owner"
                            );
                        }
                    }
                    AdoptOutcome::Missing => {
                        assert!(backend_c.load(&key).is_empty(), "no ghost transcript");
                        assert_eq!(backend_c.get_session_agent_alias(&key).unwrap(), None);
                    }
                    other => panic!("unexpected adopt outcome: {other:?}"),
                }
            });
        }
    }

    #[test]
    fn unclaim_if_ownerless_and_empty_removes_only_own_ghost() {
        use crate::session_backend::ClaimOutcome;
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();

        // A claim leaves an owner-only row on an empty session; rolling it
        // back with the same alias must remove it.
        let key = "ghost";
        assert_eq!(
            backend.claim_session_agent_alias(key, "alice").unwrap(),
            ClaimOutcome::Claimed
        );
        assert!(
            backend
                .unclaim_if_ownerless_and_empty(key, "alice")
                .unwrap()
        );
        assert_eq!(backend.get_session_agent_alias(key).unwrap(), None);

        // A row that carries a transcript is no ghost and must be preserved
        // even for a matching alias.
        let live = "live";
        backend.set_session_agent_alias(live, "bob").unwrap();
        backend.append(live, &ChatMessage::user("hello")).unwrap();
        assert!(!backend.unclaim_if_ownerless_and_empty(live, "bob").unwrap());
        assert_eq!(
            backend.get_session_agent_alias(live).unwrap(),
            Some("bob".to_string())
        );

        // Another agent's owner must never be removed.
        let foreign = "foreign";
        backend.set_session_agent_alias(foreign, "mallory").unwrap();
        assert!(
            !backend
                .unclaim_if_ownerless_and_empty(foreign, "alice")
                .unwrap()
        );
        assert_eq!(
            backend.get_session_agent_alias(foreign).unwrap(),
            Some("mallory".to_string())
        );
    }

    /// A claim must make its empty-history decision and its owner write one
    /// atomic unit. While the claim holds `BEGIN IMMEDIATE`, a second
    /// connection must not be able to insert the first transcript row between
    /// the probe and the owner write.
    #[test]
    fn claim_holds_the_write_lock_across_its_history_probe() {
        use crate::session_backend::ClaimOutcome;
        let tmp = tempfile::TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let key = "claim_write_lock";
        let gate = claim_gate::install(key);

        std::thread::scope(|scope| {
            let claim = scope.spawn(|| backend.claim_session_agent_alias(key, "alice").unwrap());
            claim_gate::wait_reached(&gate);

            // The claim is parked after its history probe and still inside its
            // transaction. A writer on another connection with no busy wait
            // must be refused rather than land between the probe and the write.
            let db = rusqlite::Connection::open(tmp.path().join("sessions/sessions.db")).unwrap();
            db.busy_timeout(std::time::Duration::ZERO).unwrap();
            let now = Utc::now().to_rfc3339();
            let denied = db.execute(
                "INSERT INTO sessions (session_key, role, content, created_at)
                 VALUES (?1, 'user', 'foreign', ?2)",
                rusqlite::params![key, now],
            );

            claim_gate::release(&gate);
            let outcome = claim.join().unwrap();
            assert_eq!(outcome, ClaimOutcome::Claimed);
            assert!(
                denied.is_err(),
                "a concurrent writer must be fenced out while the claim transaction is open"
            );
        });

        claim_gate::remove(key);
        assert_eq!(
            backend.get_session_agent_alias(key).unwrap(),
            Some("alice".to_string())
        );
    }

    // ---- created_at preservation across transcript replacement ----
    //
    // Contract: a row's `created_at` is the time its message was first
    // persisted. Replacing the transcript keeps the time of every row that
    // survives and stamps only genuinely new rows with the time of the write.

    fn nap() {
        std::thread::sleep(StdDuration::from_millis(30));
    }

    fn stamped(backend: &SqliteSessionBackend, key: &str) -> Vec<(String, chrono::DateTime<Utc>)> {
        backend
            .load_with_timestamps(key)
            .into_iter()
            .map(|m| {
                (
                    m.message.content,
                    m.created_at.expect("RFC 3339 created_at"),
                )
            })
            .collect()
    }

    fn contents(rows: &[(String, chrono::DateTime<Utc>)]) -> Vec<&str> {
        rows.iter().map(|(c, _)| c.as_str()).collect()
    }

    fn raw_created_at(backend: &SqliteSessionBackend, key: &str) -> Vec<String> {
        let conn = backend.conn.lock();
        let mut stmt = conn
            .prepare("SELECT created_at FROM sessions WHERE session_key = ?1 ORDER BY id ASC")
            .unwrap();
        stmt.query_map(params![key], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    fn row_ids(backend: &SqliteSessionBackend, key: &str) -> Vec<i64> {
        let conn = backend.conn.lock();
        let mut stmt = conn
            .prepare("SELECT id FROM sessions WHERE session_key = ?1 ORDER BY id ASC")
            .unwrap();
        stmt.query_map(params![key], |r| r.get::<_, i64>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    /// (created_at, last_activity, message_count) of `session_metadata`.
    fn meta(backend: &SqliteSessionBackend, key: &str) -> (String, String, i64) {
        let conn = backend.conn.lock();
        conn.query_row(
            "SELECT created_at, last_activity, message_count FROM session_metadata
             WHERE session_key = ?1",
            params![key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
    }

    /// Replace through the chosen route; the production route must report a write.
    fn replace(
        backend: &SqliteSessionBackend,
        via_if_exists: bool,
        key: &str,
        messages: &[ChatMessage],
        crumb: bool,
    ) {
        // The guarded route only writes to existing sessions: the first write creates it.
        if via_if_exists && backend.session_exists(key) {
            assert!(
                backend
                    .replace_conversation_state_if_exists(key, messages, crumb)
                    .unwrap()
            );
        } else {
            backend
                .replace_conversation_state(key, messages, crumb)
                .unwrap();
        }
    }

    /// Persist `messages` one prefix at a time so each row gets its own time.
    fn seed_sequentially(backend: &SqliteSessionBackend, key: &str, messages: &[ChatMessage]) {
        for n in 1..=messages.len() {
            backend
                .replace_conversation_state(key, &messages[..n], false)
                .unwrap();
            nap();
        }
    }

    fn u(text: &str) -> ChatMessage {
        ChatMessage::user(text)
    }

    fn a(text: &str) -> ChatMessage {
        ChatMessage::assistant(text)
    }

    #[test]
    fn t01_append_keeps_created_at_of_retained_rows_on_both_routes() {
        for via_if_exists in [false, true] {
            let tmp = TempDir::new().unwrap();
            let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
            replace(&backend, via_if_exists, "k", &[u("q1"), a("a1")], false);
            let before = stamped(&backend, "k");
            nap();
            replace(
                &backend,
                via_if_exists,
                "k",
                &[u("q1"), a("a1"), u("q2"), a("a2")],
                false,
            );
            let after = stamped(&backend, "k");
            assert_eq!(contents(&after), ["q1", "a1", "q2", "a2"]);
            assert_eq!(after[0].1, before[0].1, "route if_exists={via_if_exists}");
            assert_eq!(after[1].1, before[1].1, "route if_exists={via_if_exists}");
            assert!(after[2].1 > after[1].1, "new rows get a later time");
            assert!(after[3].1 >= after[2].1);
        }
    }

    #[test]
    fn t02_first_trim_inherits_body_and_stamps_breadcrumb_when_first_written() {
        for via_if_exists in [false, true] {
            for with_delta in [false, true] {
                let tmp = TempDir::new().unwrap();
                let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
                seed_sequentially(&backend, "k", &[u("q1"), a("a1"), u("q2"), a("a2")]);
                let owner = backend.admit_session_prompt_owner("k").unwrap();
                backend
                    .set_session_prompt_for_owner(&owner, "task", "keep this task", None)
                    .unwrap();
                let t = stamped(&backend, "k");
                // The breadcrumb text is arbitrary: it is identified by the flag.
                let mut next = vec![u("[older turns omitted]"), u("q2"), a("a2")];
                if with_delta {
                    next.extend([u("q3"), a("a3")]);
                }
                nap();
                replace(&backend, via_if_exists, "k", &next, true);
                let after = stamped(&backend, "k");
                let ctx = format!("if_exists={via_if_exists} delta={with_delta}");
                assert_eq!(after.len(), next.len(), "{ctx}");
                assert_eq!(after[1].1, t[2].1, "q2 keeps its time ({ctx})");
                assert_eq!(after[2].1, t[3].1, "a2 keeps its time ({ctx})");
                assert!(after[0].1 > t[3].1, "breadcrumb is written now ({ctx})");
                if with_delta {
                    assert!(after[3].1 >= after[0].1, "{ctx}");
                }
                assert_eq!(meta(&backend, "k").2, next.len() as i64, "{ctx}");
                assert_eq!(
                    backend.list_session_prompts_for_owner(&owner).unwrap()[0].content,
                    "keep this task",
                    "{ctx}"
                );
                assert_eq!(
                    backend.get_session_trim_breadcrumb("k").unwrap(),
                    Some(true)
                );
            }
        }
    }

    #[test]
    fn t03_successive_trims_never_change_a_time_once_seen() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let turn = |n: usize| [u(&format!("q{n}")), a(&format!("a{n}"))];
        let mut known: std::collections::HashMap<String, chrono::DateTime<Utc>> =
            std::collections::HashMap::new();
        let mut crumb_time = None;
        for n in 2..8 {
            // Window of the last two turns behind a breadcrumb whose text
            // changes on every trim.
            let mut next = vec![u(&format!("[omitted before turn {n}]"))];
            next.extend(turn(n - 1));
            next.extend(turn(n));
            nap();
            replace(&backend, true, "k", &next, true);
            let after = stamped(&backend, "k");
            assert_eq!(after.len(), 5);
            let crumb = *crumb_time.get_or_insert(after[0].1);
            assert_eq!(after[0].1, crumb, "the kept breadcrumb keeps its own time");
            for (content, at) in &after[1..] {
                let first_seen = *known.entry(content.clone()).or_insert(*at);
                assert_eq!(*at, first_seen, "{content} changed time at step {n}");
            }
        }
    }

    #[test]
    fn t04_repeated_messages_keep_their_own_times() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        seed_sequentially(&backend, "k", &[u("ok"), a("ok"), u("ok"), a("ok")]);
        let t = stamped(&backend, "k");
        assert!(t[0].1 < t[1].1 && t[1].1 < t[2].1 && t[2].1 < t[3].1);
        nap();
        replace(
            &backend,
            true,
            "k",
            &[u("ok"), a("ok"), u("ok"), a("ok"), u("ok"), a("ok")],
            false,
        );
        let after = stamped(&backend, "k");
        for i in 0..4 {
            assert_eq!(after[i].1, t[i].1, "row {i} must keep its own time");
        }
        assert!(after[4].1 > t[3].1 && after[5].1 >= after[4].1);
    }

    #[test]
    fn t05_ambiguous_repeats_after_a_trim_resolve_to_dropping_the_fewest_rows() {
        // Known limit: after a trim that leaves only identical
        // rows the surviving rows cannot be told apart from the dropped
        // ones. The write resolves towards discarding the fewest old rows,
        // so the retained rows inherit the EARLIEST candidate times.
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        seed_sequentially(&backend, "k", &[u("ok"), a("ok"), u("ok"), a("ok")]);
        let t = stamped(&backend, "k");
        nap();
        replace(
            &backend,
            true,
            "k",
            &[u("ok"), a("ok"), u("ok"), a("ok")],
            false,
        );
        let same = stamped(&backend, "k");
        for i in 0..4 {
            assert_eq!(same[i].1, t[i].1);
        }
        nap();
        replace(
            &backend,
            true,
            "k",
            &[u("[omitted]"), u("ok"), a("ok"), u("ok")],
            true,
        );
        let after = stamped(&backend, "k");
        assert!(after[0].1 > t[3].1, "the breadcrumb is new");
        assert_eq!(after[1].1, t[0].1);
        assert_eq!(after[2].1, t[1].1);
        assert_eq!(after[3].1, t[2].1);
    }

    #[test]
    fn t06_append_only_replace_is_atomic_with_the_flag() {
        let append = &[u("q1"), a("a1"), u("boom")][..];
        let replacement = &[u("boom")][..];
        // With the flag false on both sides every stored row stays in place
        // and only the failing tail is inserted (the append-only branch). The
        // other two cases delete and reinsert.
        for (rows, incoming_crumb) in [(append, false), (append, true), (replacement, true)] {
            let tmp = TempDir::new().unwrap();
            let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
            seed_sequentially(&backend, "k", &[u("q1"), a("a1")]);
            backend.set_session_trim_breadcrumb("k", false).unwrap();
            let before = stamped(&backend, "k");
            let meta_before = meta(&backend, "k");
            {
                let conn = backend.conn.lock();
                conn.execute_batch(
                    "CREATE TRIGGER poison_row BEFORE INSERT ON sessions
                     WHEN NEW.content = 'boom'
                     BEGIN SELECT RAISE(ABORT, 'simulated row write failure'); END;",
                )
                .unwrap();
            }
            nap();
            assert!(
                backend
                    .replace_conversation_state("k", rows, incoming_crumb)
                    .is_err()
            );
            assert!(
                backend
                    .replace_conversation_state_if_exists("k", rows, incoming_crumb)
                    .is_err()
            );
            let after = stamped(&backend, "k");
            assert_eq!(contents(&after), contents(&before));
            assert_eq!(after, before);
            assert_eq!(meta(&backend, "k"), meta_before);
            assert_eq!(
                backend.get_session_trim_breadcrumb("k").unwrap(),
                Some(false)
            );
        }
    }

    #[test]
    fn t07_legacy_flattened_rows_are_inherited_as_is_and_nothing_is_invented() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        backend.append("k", &u("q1")).unwrap();
        backend.append("k", &a("a1")).unwrap();
        backend.append("k", &u("q2")).unwrap();
        {
            let conn = backend.conn.lock();
            conn.execute(
                "UPDATE sessions SET created_at = '2020-01-01T00:00:00+00:00'
                 WHERE content = 'q1'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE sessions SET created_at = 'ayer' WHERE content = 'a1'",
                [],
            )
            .unwrap();
        }
        let raw_before = raw_created_at(&backend, "k");
        nap();
        replace(
            &backend,
            true,
            "k",
            &[u("q1"), a("a1"), u("q2"), a("a2")],
            false,
        );
        let raw_after = raw_created_at(&backend, "k");
        assert_eq!(raw_after[..3], raw_before[..3], "inherited verbatim");
        assert_eq!(raw_after[0], "2020-01-01T00:00:00+00:00");
        assert_eq!(raw_after[1], "ayer");
        let rows = backend.load_with_timestamps("k");
        assert!(rows[1].created_at.is_none(), "unparseable stays unknown");
        assert!(rows[3].created_at.unwrap() > rows[2].created_at.unwrap());

        // Empty transcript: rows go away, metadata stays, nothing is touched.
        let meta_before = meta(&backend, "k");
        nap();
        replace(&backend, true, "k", &[], true);
        assert!(backend.load("k").is_empty());
        let meta_after = meta(&backend, "k");
        assert_eq!(meta_after.2, 0);
        assert_eq!(meta_after.1, meta_before.1, "last_activity untouched");
        assert_eq!(meta_after.0, meta_before.0);
    }

    #[test]
    fn t08_last_activity_is_the_write_time_and_never_an_inherited_time() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        seed_sequentially(&backend, "k", &[u("q1"), a("a1"), u("q2"), a("a2")]);
        let created = meta(&backend, "k").0;
        let cases: [Vec<ChatMessage>; 3] = [
            vec![u("[omitted]"), u("q2"), a("a2")],
            vec![u("[omitted]"), u("q2"), a("a2"), u("q3"), a("a3")],
            vec![u("[omitted]"), u("q3"), a("a3")],
        ];
        for next in cases {
            nap();
            let before_call = Utc::now();
            replace(&backend, true, "k", &next, true);
            let (created_now, last_activity, count) = meta(&backend, "k");
            let last_activity = chrono::DateTime::parse_from_rfc3339(&last_activity)
                .unwrap()
                .with_timezone(&Utc);
            assert!(last_activity >= before_call);
            let newest_inherited = stamped(&backend, "k")
                .iter()
                .map(|(_, t)| *t)
                .filter(|t| *t < before_call)
                .max()
                .unwrap();
            assert!(last_activity > newest_inherited);
            assert_eq!(created_now, created, "session creation time is untouched");
            assert_eq!(count, next.len() as i64);
        }
    }

    #[test]
    fn t09_kept_breadcrumb_takes_the_new_text_and_keeps_its_time() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        replace(
            &backend,
            true,
            "k",
            &[u("[omitted v1]"), u("q"), a("a")],
            true,
        );
        let first = stamped(&backend, "k");
        nap();
        replace(
            &backend,
            true,
            "k",
            &[u("[omitted v2]"), u("q"), a("a"), u("q2"), a("a2")],
            true,
        );
        let after = stamped(&backend, "k");
        assert_eq!(after[0].0, "[omitted v2]", "content comes from the write");
        assert_eq!(after[0].1, first[0].1);
        assert_eq!(after[1].1, first[1].1);
        assert_eq!(after[2].1, first[2].1);
        assert!(after[3].1 > first[2].1);
    }

    #[test]
    fn t10_flag_true_without_a_breadcrumb_row_is_a_documented_limit() {
        // Known limit: with both flags true the first row is
        // assumed to be the breadcrumb. If the flag lies, the new first row
        // inherits the time of the old first row.
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        for n in 1..=5 {
            let all = [u("X"), u("u1"), a("a1"), u("u2"), a("a2")];
            replace(&backend, true, "k", &all[..n], true);
            nap();
        }
        let t = stamped(&backend, "k");
        replace(
            &backend,
            true,
            "k",
            &[u("u1"), a("a1"), u("u2"), a("a2")],
            true,
        );
        let after = stamped(&backend, "k");
        assert_eq!(contents(&after), ["u1", "a1", "u2", "a2"]);
        assert_eq!(after[0].1, t[0].1, "u1 inherits the time of X");
        assert_eq!(after[1].1, t[2].1);
        assert_eq!(after[2].1, t[3].1);
        assert_eq!(after[3].1, t[4].1);
    }

    #[test]
    fn t11_breadcrumb_is_identified_by_provenance_not_by_text() {
        // (i) a plain user message that reads like a breadcrumb, flags false/false.
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        seed_sequentially(&backend, "i", &[u("[omitted]"), u("q"), a("a")]);
        let t = stamped(&backend, "i");
        replace(
            &backend,
            true,
            "i",
            &[u("[omitted]"), u("q"), a("a"), u("q2")],
            false,
        );
        let after = stamped(&backend, "i");
        for k in 0..3 {
            assert_eq!(after[k].1, t[k].1, "(i) row {k}");
        }

        // (ii) legacy row, stored flag NULL: the incoming breadcrumb is new,
        // no time is invented for it, and the body still inherits.
        seed_sequentially(&backend, "ii", &[u("[legacy omitted]"), u("q"), a("a")]);
        {
            let conn = backend.conn.lock();
            conn.execute(
                "UPDATE session_metadata SET trim_breadcrumb = NULL WHERE session_key = 'ii'",
                [],
            )
            .unwrap();
        }
        let t = stamped(&backend, "ii");
        nap();
        replace(
            &backend,
            true,
            "ii",
            &[u("[omitted]"), u("q"), a("a")],
            true,
        );
        let after = stamped(&backend, "ii");
        assert!(
            after[0].1 > t[2].1,
            "(ii) crumb is new, not the legacy time"
        );
        assert_eq!(after[1].1, t[1].1);
        assert_eq!(after[2].1, t[2].1);

        // (iii) the breadcrumb disappears (true -> false). The rows are seeded
        // one at a time so that every row has a time of its own and the
        // assertions below tell the breadcrumb's time from the body's.
        seed_sequentially(&backend, "iii", &[u("[omitted]"), u("q"), a("a")]);
        replace(
            &backend,
            true,
            "iii",
            &[u("[omitted]"), u("q"), a("a")],
            true,
        );
        let t = stamped(&backend, "iii");
        assert!(t[1].1 < t[2].1, "(iii) the body rows have distinct times");
        nap();
        replace(
            &backend,
            true,
            "iii",
            &[u("q"), a("a"), u("q2"), a("a2")],
            false,
        );
        let after = stamped(&backend, "iii");
        assert_eq!(after[0].1, t[1].1, "(iii) q");
        assert_eq!(after[1].1, t[2].1, "(iii) a");

        // (iv) rewrite_messages with the stored flag false (set by the write
        // above) inherits like the other paths; the stored-flag-true case is
        // t11b.
        nap();
        let t = stamped(&backend, "iii");
        backend
            .rewrite_messages("iii", &[u("q"), a("a"), u("q2"), a("a2"), u("q3")])
            .unwrap();
        let after = stamped(&backend, "iii");
        assert_eq!(contents(&after), ["q", "a", "q2", "a2", "q3"]);
        assert_eq!(after[0].1, t[0].1);
        assert!(after[4].1 > t[3].1);
    }

    #[test]
    fn t11b_bare_rewrite_keeps_the_times_of_a_stored_breadcrumb_and_its_rows() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        let transcript = [u("[omitted]"), u("q"), a("a")];
        for n in 1..=transcript.len() {
            backend
                .replace_conversation_state("k", &transcript[..n], true)
                .unwrap();
            nap();
        }
        let t = stamped(&backend, "k");

        // An unchanged transcript keeps every time, the breadcrumb included.
        nap();
        backend.rewrite_messages("k", &transcript).unwrap();
        let after = stamped(&backend, "k");
        for k in 0..3 {
            assert_eq!(after[k].1, t[k].1, "unchanged row {k}");
        }

        // A new turn on top: the retained rows keep their times, only the new one is stamped.
        nap();
        backend
            .rewrite_messages("k", &[u("[omitted]"), u("q"), a("a"), u("q2"), a("a2")])
            .unwrap();
        let after = stamped(&backend, "k");
        for k in 0..3 {
            assert_eq!(after[k].1, t[k].1, "retained row {k}");
        }
        assert!(after[3].1 > t[2].1);

        // Emptying the transcript while the flag is still set must not fail.
        backend.rewrite_messages("k", &[]).unwrap();
        assert!(backend.load("k").is_empty());
    }

    #[test]
    fn t12_sessions_without_metadata_follow_the_existing_contract() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        assert!(
            !backend
                .replace_conversation_state_if_exists("nope", &[u("x")], false)
                .unwrap()
        );
        assert!(backend.load("nope").is_empty());
        assert!(!backend.session_exists("nope"));
        backend
            .replace_conversation_state("fresh", &[u("x"), a("y")], false)
            .unwrap();
        assert_eq!(meta(&backend, "fresh").2, 2);
        assert_eq!(backend.load("fresh").len(), 2);
    }

    #[test]
    fn t13_replacing_one_session_leaves_the_others_untouched() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        seed_sequentially(&backend, "k", &[u("q1"), a("a1")]);
        seed_sequentially(&backend, "other", &[u("o1"), a("o2")]);
        let other_rows = stamped(&backend, "other");
        let other_ids = row_ids(&backend, "other");
        let other_meta = meta(&backend, "other");
        replace(&backend, true, "k", &[u("q1"), a("a1"), u("q2")], false);
        replace(
            &backend,
            true,
            "k",
            &[u("[omitted]"), u("q2"), a("a2")],
            true,
        );
        assert_eq!(stamped(&backend, "other"), other_rows);
        assert_eq!(row_ids(&backend, "other"), other_ids);
        assert_eq!(meta(&backend, "other"), other_meta);
    }

    #[test]
    fn t20_a_trim_that_also_drops_the_stored_tail_keeps_the_retained_times() {
        // A stream stopped mid-reply stores the partial text and the
        // interruption marker as the last row, but the live agent never held
        // that row. Its next write therefore lacks it, and it may trim the
        // start in the same write.
        for via_if_exists in [false, true] {
            let tmp = TempDir::new().unwrap();
            let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
            seed_sequentially(
                &backend,
                "k",
                &[u("q1"), a("a1"), u("q2"), a("partial\n\n[interrupted]")],
            );
            let t = stamped(&backend, "k");
            nap();
            replace(
                &backend,
                via_if_exists,
                "k",
                &[u("[omitted]"), u("q2"), u("q3"), a("a3")],
                true,
            );
            let after = stamped(&backend, "k");
            assert_eq!(after.len(), 4);
            assert!(after[0].1 > t[3].1, "the breadcrumb is new");
            assert_eq!(
                after[1].1, t[2].1,
                "q2 survives the trim and keeps its time"
            );
            assert!(after[2].1 > t[3].1 && after[3].1 >= after[2].1);
        }
    }

    #[test]
    fn t14_longest_overlap_wins() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        seed_sequentially(&backend, "k", &[u("x"), u("a"), u("a")]);
        let t = stamped(&backend, "k");
        nap();
        replace(&backend, true, "k", &[u("a"), u("a"), u("y")], false);
        let after = stamped(&backend, "k");
        assert_eq!(after[0].1, t[1].1);
        assert_eq!(after[1].1, t[2].1);
        assert!(after[2].1 > t[2].1);
    }

    #[test]
    fn t15_append_only_replace_does_not_delete_rows() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        seed_sequentially(&backend, "k", &[u("q1"), a("a1")]);
        {
            let conn = backend.conn.lock();
            conn.execute_batch(
                "CREATE TRIGGER no_delete BEFORE DELETE ON sessions
                 BEGIN SELECT RAISE(ABORT, 'rows must not be deleted'); END;",
            )
            .unwrap();
        }
        let ids = row_ids(&backend, "k");
        replace(&backend, true, "k", &[u("q1"), a("a1"), u("q2")], false);
        assert_eq!(row_ids(&backend, "k")[..2], ids[..]);
        replace(&backend, true, "k", &[u("q1"), a("a1"), u("q2")], false);
        assert_eq!(row_ids(&backend, "k").len(), 3);
    }

    #[test]
    fn t18_same_text_with_another_role_is_a_new_message() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        replace(&backend, true, "k", &[u("x")], false);
        let t = stamped(&backend, "k");
        nap();
        replace(&backend, true, "k", &[a("x")], false);
        assert!(stamped(&backend, "k")[0].1 > t[0].1);
    }

    #[test]
    fn replacement_keeps_the_full_text_index_in_sync() {
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        seed_sequentially(&backend, "k", &[u("alpha"), a("bravo"), u("charlie")]);
        replace(
            &backend,
            true,
            "k",
            &[u("[omitted]"), a("bravo"), u("charlie"), a("delta")],
            true,
        );
        let hits = |q: &str| {
            backend
                .search(&SessionQuery {
                    keyword: Some(q.to_string()),
                    limit: Some(10),
                })
                .len()
        };
        assert_eq!(hits("alpha"), 0, "a dropped row leaves the index");
        assert_eq!(hits("bravo"), 1);
        assert_eq!(hits("delta"), 1);
        let conn = backend.conn.lock();
        conn.execute(
            "INSERT INTO sessions_fts(sessions_fts, rank) VALUES('integrity-check', 1)",
            [],
        )
        .unwrap();
    }

    fn rows_of(spec: &[&str]) -> Vec<StoredRow> {
        spec.iter()
            .enumerate()
            .map(|(i, s)| StoredRow {
                role: "user".into(),
                content: (*s).into(),
                created_at: format!("t{i}"),
            })
            .collect()
    }

    fn msgs_of(spec: &[&str]) -> Vec<ChatMessage> {
        spec.iter().map(|s| u(s)).collect()
    }

    fn sources(old: &[&str], new: &[&str], old_crumb: bool, new_crumb: bool) -> Vec<Option<usize>> {
        stamp_sources(&rows_of(old), &msgs_of(new), old_crumb, new_crumb)
    }

    #[test]
    fn t16_stamp_sources_table() {
        let n = None;
        let s = Some;
        assert_eq!(sources(&[], &[], false, false), vec![]);
        assert_eq!(
            sources(&["a", "b"], &["a", "b"], false, false),
            [s(0), s(1)]
        );
        assert_eq!(
            sources(&["a", "b"], &["a", "b", "c"], false, false),
            [s(0), s(1), n]
        );
        assert_eq!(sources(&["a", "b"], &["x", "y"], false, false), [n, n]);
        // First trim: the breadcrumb is new, the retained body inherits.
        assert_eq!(
            sources(
                &["q1", "a1", "q2", "a2"],
                &["C", "q2", "a2", "q3", "a3"],
                false,
                true
            ),
            [n, s(2), s(3), n, n]
        );
        // Both flags: the breadcrumb keeps its time whatever its text.
        assert_eq!(
            sources(&["C", "q2", "a2"], &["C2", "a2", "q3"], true, true),
            [s(0), s(2), n]
        );
        // The breadcrumb disappears.
        assert_eq!(
            sources(&["C", "q", "a"], &["q", "a", "q2"], true, false),
            [s(1), s(2), n]
        );
        // Guards: empty sides with breadcrumb flags set.
        assert_eq!(sources(&[], &[], true, true), vec![]);
        assert_eq!(sources(&["C"], &[], true, true), vec![]);
        assert_eq!(sources(&[], &["x"], true, true), [n]);
        assert_eq!(sources(&["C"], &["C2"], true, true), [s(0)]);
        // Fallback after a full match must not index out of range.
        assert_eq!(
            sources(&["a", "b", "x", "a", "b", "a"], &["a", "b"], false, false),
            [s(0), s(1)]
        );
        assert_eq!(
            sources(&["a", "a", "a", "a"], &["a", "a"], false, false),
            [s(0), s(1)]
        );
        // A trim that also changes the tail: the run that precedes the changed
        // row still inherits.
        assert_eq!(
            sources(&["q1", "a1", "q2", "a2"], &["C", "q2", "a2x"], false, true),
            [n, s(2), n]
        );
        // Equal runs: the earliest one is chosen, which drops the fewest rows.
        assert_eq!(
            sources(&["x", "a", "y", "a"], &["a", "z"], false, false),
            [s(1), n]
        );
        // Content changed in the middle: only the common prefix inherits.
        assert_eq!(
            sources(
                &["q1", "a1", "q2", "a2"],
                &["q1", "a1x", "q2", "a2"],
                false,
                false
            ),
            [s(0), n, n, n]
        );
        // A changed tail keeps what precedes it.
        assert_eq!(
            sources(
                &["q1", "a1", "q2", "a2"],
                &["q1", "a1", "q2", "a2x"],
                false,
                false
            ),
            [s(0), s(1), s(2), n]
        );
    }

    #[test]
    fn t16_stamp_sources_is_linear_on_long_identical_input() {
        let spec: Vec<&str> = vec!["ok"; 50_000];
        let started = std::time::Instant::now();
        let out = sources(&spec, &spec, false, false);
        assert!(started.elapsed() < StdDuration::from_secs(5));
        assert!(out.iter().enumerate().all(|(i, x)| *x == Some(i)));
    }

    /// Randomised appends, trims, cancellations, no-op rewrites and clears
    /// over unique contents. Independent oracle: a message that is still in
    /// the stored transcript keeps the time it was first seen with; the
    /// transcript read back equals the transcript written; counts agree.
    #[test]
    fn c3_random_replacements_preserve_times_and_content() {
        let seed: u64 = 0x5eed_c0de;
        eprintln!("c3 seed = {seed:#x}");
        let mut state = seed;
        let mut rnd = move |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        let tmp = TempDir::new().unwrap();
        let backend = SqliteSessionBackend::new(tmp.path()).unwrap();
        for (route, key) in [(false, "plain"), (true, "guarded")] {
            let mut fresh = 0usize;
            let mut next_msg = |prefix: &str| {
                fresh += 1;
                if fresh.is_multiple_of(2) {
                    a(&format!("{prefix}{fresh}"))
                } else {
                    u(&format!("{prefix}{fresh}"))
                }
            };
            let mut current: Vec<ChatMessage> = Vec::new();
            let mut crumb = false;
            let mut crumb_time: Option<chrono::DateTime<Utc>> = None;
            let mut known: std::collections::HashMap<(String, String), chrono::DateTime<Utc>> =
                std::collections::HashMap::new();
            for step in 0..250 {
                let was_crumb = crumb;
                let mut next = current.clone();
                match rnd(10) {
                    0..=3 => {
                        for _ in 0..=rnd(3) {
                            next.push(next_msg("m"));
                        }
                    }
                    4..=6 if next.len() > 3 => {
                        let first_body = usize::from(crumb);
                        let drop = 1 + rnd((next.len() - first_body - 1).min(3));
                        next.drain(first_body..first_body + drop);
                        if crumb {
                            next[0] = next_msg("crumb");
                        } else {
                            next.insert(0, next_msg("crumb"));
                        }
                        crumb = true;
                        if rnd(2) == 0 {
                            next.push(next_msg("m"));
                        }
                    }
                    7 if next.len() > 1 + usize::from(crumb) => {
                        let last = next.len() - 1;
                        next[last] = next_msg("cancelled");
                    }
                    8 => {}
                    9 if rnd(4) == 0 => {
                        next.clear();
                        crumb = false;
                    }
                    _ => next.push(next_msg("m")),
                }
                if next.is_empty() {
                    crumb = false;
                }
                let before_max = known.values().max().copied();
                replace(&backend, route, key, &next, crumb);
                let after = stamped(&backend, key);
                let expected: Vec<&str> = next.iter().map(|m| m.content.as_str()).collect();
                assert_eq!(contents(&after), expected, "step {step}");
                assert_eq!(
                    backend
                        .load(key)
                        .iter()
                        .map(|m| m.role.clone())
                        .collect::<Vec<_>>(),
                    next.iter().map(|m| m.role.clone()).collect::<Vec<_>>(),
                    "roles at step {step}"
                );
                assert_eq!(meta(&backend, key).2, next.len() as i64, "step {step}");
                assert_eq!(row_ids(&backend, key).len(), next.len(), "step {step}");
                for (i, (content, at)) in after.iter().enumerate() {
                    let is_crumb = crumb && i == 0;
                    if is_crumb {
                        if was_crumb && crumb_time.is_some() {
                            assert_eq!(Some(*at), crumb_time, "crumb time, step {step}");
                        } else {
                            crumb_time = Some(*at);
                        }
                        continue;
                    }
                    let id = (content.clone(), next[i].role.clone());
                    match known.get(&id) {
                        Some(first) => assert_eq!(at, first, "{content} changed, step {step}"),
                        None => {
                            if let Some(max) = before_max {
                                assert!(*at >= max, "new row older than known ones, step {step}");
                            }
                            known.insert(id, *at);
                        }
                    }
                }
                if !crumb {
                    crumb_time = None;
                }
                current = next;
            }
        }
    }

    #[test]
    fn t19_replacements_do_not_fail_with_database_is_locked_under_contention() {
        let tmp = TempDir::new().unwrap();
        let writer = SqliteSessionBackend::new(tmp.path()).unwrap();
        let other = SqliteSessionBackend::new(tmp.path()).unwrap();
        writer
            .replace_conversation_state("mine", &[u("seed")], false)
            .unwrap();
        let handle = std::thread::spawn(move || {
            for i in 0..300 {
                other
                    .append("theirs", &u(&format!("noise {i}")))
                    .expect("other handle write");
            }
        });
        let mut transcript = vec![u("seed")];
        for i in 0..300 {
            transcript.push(u(&format!("turn {i}")));
            assert!(
                writer
                    .replace_conversation_state_if_exists("mine", &transcript, false)
                    .expect("replacement must not fail under contention")
            );
        }
        handle.join().unwrap();
        assert_eq!(writer.load("mine").len(), transcript.len());
    }

    #[test]
    fn reconcile_holds_off_a_second_writer_until_it_has_written() {
        use crate::session_backend::{ConversationReconciliation, SessionBackend};
        let tmp = tempfile::TempDir::new().unwrap();
        let store = SqliteSessionBackend::new(tmp.path()).unwrap();
        SessionBackend::append(&store, "s", &ChatMessage::user("old")).unwrap();
        SessionBackend::append(&store, "s", &ChatMessage::assistant("kept")).unwrap();
        let other = Connection::open(SqliteSessionBackend::db_path(tmp.path())).unwrap();
        other.busy_timeout(std::time::Duration::ZERO).unwrap();

        let mut calls = 0;
        store
            .reconcile_conversation_state("s", &mut |messages, _| {
                calls += 1;
                if calls == 2 {
                    assert!(
                        other.execute_batch("BEGIN IMMEDIATE").is_err(),
                        "no writer may get in between the read and the write"
                    );
                }
                ConversationReconciliation::Replace {
                    messages: messages[1..].to_vec(),
                    breadcrumb_present: false,
                }
            })
            .unwrap();

        assert_eq!(calls, 2);
        assert_eq!(SessionBackend::try_load(&store, "s").unwrap().len(), 1);
    }

    #[test]
    fn reconcile_leaves_the_transcript_when_its_write_fails() {
        use crate::session_backend::{ConversationReconciliation, SessionBackend};
        let tmp = tempfile::TempDir::new().unwrap();
        let store = SqliteSessionBackend::new(tmp.path()).unwrap();
        SessionBackend::append(&store, "s", &ChatMessage::user("old")).unwrap();
        SessionBackend::append(&store, "s", &ChatMessage::assistant("kept")).unwrap();
        Connection::open(SqliteSessionBackend::db_path(tmp.path()))
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER refuse_rows BEFORE INSERT ON sessions \
                 BEGIN SELECT RAISE(ABORT, 'forced'); END;",
            )
            .unwrap();

        let outcome = store.reconcile_conversation_state("s", &mut |messages, _| {
            ConversationReconciliation::Replace {
                messages: messages[1..].to_vec(),
                breadcrumb_present: false,
            }
        });

        assert!(outcome.is_err());
        assert_eq!(SessionBackend::try_load(&store, "s").unwrap().len(), 2);
    }

    #[test]
    fn reconcile_reports_a_transcript_deleted_after_its_first_look() {
        use crate::session_backend::{ConversationReconciliation, SessionBackend};
        let tmp = tempfile::TempDir::new().unwrap();
        let store = SqliteSessionBackend::new(tmp.path()).unwrap();
        let other = SqliteSessionBackend::new(tmp.path()).unwrap();
        SessionBackend::append(&store, "s", &ChatMessage::user("old")).unwrap();

        let mut seen = Vec::new();
        store
            .reconcile_conversation_state("s", &mut |messages, _| {
                if seen.is_empty() {
                    SessionBackend::delete_session(&other, "s").unwrap();
                }
                seen.push(messages.len());
                ConversationReconciliation::Replace {
                    messages,
                    breadcrumb_present: false,
                }
            })
            .unwrap();

        assert_eq!(seen, [1, 0]);
        assert!(SessionBackend::try_load(&store, "s").unwrap().is_empty());
    }

    #[test]
    fn reconcile_creates_nothing_for_a_missing_session() {
        use crate::session_backend::SessionBackend;
        let tmp = tempfile::TempDir::new().unwrap();
        let store = SqliteSessionBackend::new(tmp.path()).unwrap();

        store
            .reconcile_conversation_state("absent", &mut |_, _| {
                panic!("there is nothing to decide about")
            })
            .unwrap();

        assert!(SessionBackend::list_sessions(&store).is_empty());
    }
}
