//! Read-only legacy session ownership migration helpers.
//!
//! This module deliberately does not implement a runtime session backend. It
//! opens the pre-native SQLite/JSONL files only while the installation is still
//! in legacy mode, so the operator command cannot compete with native writers
//! or create a second source of session state.

use super::super::filesystem;
use super::super::installation::{InstallationGuard, NativeBackend};
use super::readers::read_jsonl;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub enum ClaimResult {
    Claimed,
    Conflict(String),
    Missing,
}

fn io_error(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

fn sessions_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("sessions")
}

fn jsonl_session_path(data_dir: &Path, key: &str) -> PathBuf {
    let key = zeroclaw_api::session_keys::sanitize_session_key(key);
    sessions_dir(data_dir).join(format!("{key}.jsonl"))
}

fn legacy_guard(data_dir: &Path) -> io::Result<InstallationGuard> {
    let guard = InstallationGuard::acquire(&sessions_dir(data_dir)).map_err(io_error)?;
    guard.require_legacy()?;
    Ok(guard)
}

fn sqlite_path(data_dir: &Path) -> PathBuf {
    sessions_dir(data_dir).join("sessions.db")
}

fn sqlite_connection(data_dir: &Path, write: bool) -> io::Result<Connection> {
    let path = sqlite_path(data_dir);
    if !path.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("legacy session database does not exist: {}", path.display()),
        ));
    }
    let flags = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let conn = Connection::open_with_flags(path, flags).map_err(io_error)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(io_error)?;
    Ok(conn)
}

fn table_exists(conn: &Connection, table: &str) -> io::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [table],
        |row| row.get(0),
    )
    .map_err(io_error)
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> io::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
        params![table, column],
        |row| row.get(0),
    )
    .map_err(io_error)
}

fn sqlite_keys(conn: &Connection) -> io::Result<Vec<String>> {
    let has_sessions = table_exists(conn, "sessions")?;
    let has_metadata = table_exists(conn, "session_metadata")?;
    let sql = match (has_sessions, has_metadata) {
        (true, true) => {
            "SELECT session_key FROM session_metadata UNION SELECT session_key FROM sessions ORDER BY session_key"
        }
        (true, false) => "SELECT DISTINCT session_key FROM sessions ORDER BY session_key",
        (false, true) => "SELECT session_key FROM session_metadata ORDER BY session_key",
        (false, false) => return Ok(Vec::new()),
    };
    let mut statement = conn.prepare(sql).map_err(io_error)?;
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(io_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(io_error)
}

fn sqlite_owner(conn: &Connection, key: &str) -> io::Result<Option<String>> {
    if !table_exists(conn, "session_metadata")?
        || !column_exists(conn, "session_metadata", "agent_alias")?
    {
        return Ok(None);
    }
    conn.query_row(
        "SELECT agent_alias FROM session_metadata WHERE session_key=?1",
        [key],
        |row| row.get(0),
    )
    .optional()
    .map_err(io_error)
}

fn sqlite_message_count(conn: &Connection, key: &str) -> io::Result<usize> {
    if !table_exists(conn, "sessions")? {
        return Ok(0);
    }
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sessions WHERE session_key=?1",
            [key],
            |row| row.get(0),
        )
        .map_err(io_error)?;
    usize::try_from(count).map_err(io_error)
}

fn jsonl_files(data_dir: &Path) -> io::Result<Vec<(String, usize)>> {
    let directory = sessions_dir(data_dir);
    if !directory.is_dir() {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    for entry in fs::read_dir(directory).map_err(io_error)? {
        let path = entry.map_err(io_error)?.path();
        if path.extension().and_then(|value| value.to_str()) != Some("jsonl") || !path.is_file() {
            continue;
        }
        let key = path
            .file_stem()
            .and_then(|value| value.to_str())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid legacy JSONL name"))?
            .to_owned();
        let file = filesystem::reader(&path).map_err(io_error)?;
        let count = read_jsonl(file).map_err(io_error)?.len();
        if count > 0 {
            result.push((key, count));
        }
    }
    result.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(result)
}

pub fn list_unowned(data_dir: &Path, backend: NativeBackend) -> io::Result<Vec<(String, usize)>> {
    let _guard = legacy_guard(data_dir)?;
    match backend {
        NativeBackend::Jsonl => Ok(jsonl_files(data_dir)?),
        NativeBackend::Sqlite => {
            let conn = sqlite_connection(data_dir, false)?;
            let mut result = Vec::new();
            for key in sqlite_keys(&conn)? {
                if sqlite_owner(&conn, &key)?.is_some() {
                    continue;
                }
                let count = sqlite_message_count(&conn, &key)?;
                if count > 0 {
                    result.push((key, count));
                }
            }
            Ok(result)
        }
    }
}

pub fn session_exists(data_dir: &Path, backend: NativeBackend, key: &str) -> io::Result<bool> {
    let _guard = legacy_guard(data_dir)?;
    match backend {
        NativeBackend::Jsonl => Ok(jsonl_session_path(data_dir, key).is_file()),
        NativeBackend::Sqlite => {
            let conn = sqlite_connection(data_dir, false)?;
            Ok(sqlite_keys(&conn)?.iter().any(|candidate| candidate == key))
        }
    }
}

pub fn claim(
    data_dir: &Path,
    backend: NativeBackend,
    key: &str,
    alias: &str,
) -> io::Result<ClaimResult> {
    let _guard = legacy_guard(data_dir)?;
    match backend {
        NativeBackend::Jsonl => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "legacy JSONL sessions do not have an atomic ownership metadata store",
        )),
        NativeBackend::Sqlite => {
            let mut conn = sqlite_connection(data_dir, true)?;
            if !table_exists(&conn, "session_metadata")?
                || !column_exists(&conn, "session_metadata", "agent_alias")?
            {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "legacy SQLite session metadata has no agent_alias column",
                ));
            }
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(io_error)?;
            let exists: bool = tx
                .query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM sessions WHERE session_key=?1
                        UNION ALL
                        SELECT 1 FROM session_metadata WHERE session_key=?1
                    )",
                    [key],
                    |row| row.get(0),
                )
                .map_err(io_error)?;
            if !exists {
                return Ok(ClaimResult::Missing);
            }
            let owner: Option<String> = tx
                .query_row(
                    "SELECT agent_alias FROM session_metadata WHERE session_key=?1",
                    [key],
                    |row| row.get(0),
                )
                .optional()
                .map_err(io_error)?;
            if let Some(owner) = owner.filter(|value| !value.is_empty()) {
                return Ok(ClaimResult::Conflict(owner));
            }
            let metadata_exists: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM session_metadata WHERE session_key=?1)",
                    [key],
                    |row| row.get(0),
                )
                .map_err(io_error)?;
            if metadata_exists {
                let changed = tx
                    .execute(
                        "UPDATE session_metadata SET agent_alias=?2 WHERE session_key=?1 AND (agent_alias IS NULL OR agent_alias='')",
                        params![key, alias],
                    )
                    .map_err(io_error)?;
                if changed == 0 {
                    return Ok(ClaimResult::Conflict(
                        "another process claimed the session".into(),
                    ));
                }
            } else {
                let (created_at, last_activity, message_count): (Option<String>, Option<String>, i64) = tx
                    .query_row(
                        "SELECT MIN(created_at), MAX(created_at), COUNT(*) FROM sessions WHERE session_key=?1",
                        [key],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .map_err(io_error)?;
                let now = chrono::Utc::now().to_rfc3339();
                let created_at = created_at.unwrap_or_else(|| now.clone());
                let last_activity = last_activity.unwrap_or_else(|| now.clone());
                tx.execute(
                    "INSERT INTO session_metadata (session_key, created_at, last_activity, message_count, agent_alias)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![key, created_at, last_activity, message_count, alias],
                )
                .map_err(io_error)?;
            }
            tx.commit().map_err(io_error)?;
            Ok(ClaimResult::Claimed)
        }
    }
}
