//! Rebuildable session discovery index.
//!
//! Event streams remain canonical. This module stores only the latest projected
//! summary needed to enumerate sessions quickly; it carries no execution
//! authority and can always be rebuilt from committed events.

use super::*;
use rusqlite::{Connection, params};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use zeroclaw_api::session_events::catalog::SessionIndexRecord;

const JSONL_INDEX_FILE: &str = "session-index.jsonl";

/// Replace the rebuildable index with records projected from committed events.
pub fn replace(
    data_dir: &Path,
    backend: &str,
    records: &[SessionIndexRecord],
) -> Result<(), AppendError> {
    match backend {
        "sqlite" => replace_sqlite(data_dir, records),
        "jsonl" => replace_jsonl(data_dir, records),
        other => Err(AppendError::StorageUnavailable(format!(
            "unsupported event backend `{other}`"
        ))),
    }
}

/// Read discovery metadata, filtering logical deletions, temporary sessions and owners.
pub fn read_records(
    data_dir: &Path,
    backend: &str,
    owner: Option<&zeroclaw_api::principal::PrincipalId>,
) -> Result<Vec<SessionIndexRecord>, ReadError> {
    let records = match backend {
        "sqlite" => {
            let store = SqliteEventStore::open(data_dir)
                .map_err(|error| ReadError::StorageUnavailable(error.to_string()))?;
            store
                .with_connection(|connection| {
                    load_sqlite_records(connection, owner)
                        .map_err(|error| AppendError::StorageUnavailable(error.to_string()))
                })
                .map_err(|error| ReadError::StorageUnavailable(error.to_string()))?
        }
        "jsonl" => load_jsonl_records(
            &data_dir
                .join("sessions/session-events-jsonl")
                .join(JSONL_INDEX_FILE),
        )?,
        other => {
            return Err(ReadError::StorageUnavailable(format!(
                "unsupported event backend `{other}`"
            )));
        }
    };
    let mut records: Vec<_> = records
        .into_values()
        .filter(|record| {
            owner.is_none_or(|owner| record.owner_principal_id.as_ref() == Some(owner))
                && !record.deleted
                && record
                    .metadata
                    .get("session_kind")
                    .and_then(serde_json::Value::as_str)
                    != Some("temporary")
        })
        .collect();
    records.sort_by(|left, right| {
        right
            .last_activity
            .cmp(&left.last_activity)
            .then_with(|| left.stream_id.cmp(&right.stream_id))
    });
    Ok(records)
}

fn replace_sqlite(data_dir: &Path, records: &[SessionIndexRecord]) -> Result<(), AppendError> {
    let store = SqliteEventStore::open(data_dir)?;
    store.with_connection(|connection| {
        ensure_sqlite_schema(connection)?;
        let tx = connection.unchecked_transaction().map_err(map_sqlite)?;
        tx.execute("DELETE FROM session_index", [])
            .map_err(map_sqlite)?;
        for record in records {
            upsert_sqlite(&tx, record)?;
        }
        tx.commit().map_err(map_sqlite)
    })
}

fn replace_jsonl(data_dir: &Path, records: &[SessionIndexRecord]) -> Result<(), AppendError> {
    let root = data_dir.join("sessions/session-events-jsonl");
    filesystem::directory(&root)?;
    let path = root.join(JSONL_INDEX_FILE);
    let temporary = root.join(format!("{JSONL_INDEX_FILE}.{}.tmp", EventId::new()));
    let mut file = filesystem::file(&temporary, true).map_err(filesystem::storage)?;
    for record in records {
        file.write_all(&zeroclaw_api::session_events::canonical_json(record)?)
            .map_err(filesystem::storage)?;
        file.write_all(b"\n").map_err(filesystem::storage)?;
    }
    file.sync_all().map_err(filesystem::storage)?;
    drop(file);
    fs::rename(&temporary, &path).map_err(filesystem::storage)?;
    filesystem::sync_directory(&root)
}

fn ensure_sqlite_schema(connection: &Connection) -> Result<(), AppendError> {
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS session_index (
               stream_id TEXT PRIMARY KEY,
               session_id TEXT NOT NULL,
               owner_principal_id TEXT,
               creation_source TEXT,
               title TEXT,
               created_at INTEGER NOT NULL,
               last_activity INTEGER NOT NULL,
               first_user_message_id TEXT,
               first_user_preview TEXT,
               cwd TEXT,
               git_remote TEXT,
               git_branch TEXT,
               git_commit TEXT,
               provider TEXT,
               model TEXT,
               category TEXT,
               project TEXT,
               parent_stream_id TEXT,
               parent_agent TEXT,
               owning_agent TEXT,
               closed INTEGER NOT NULL,
               deleted INTEGER NOT NULL,
               head_sequence INTEGER NOT NULL,
               message_count INTEGER NOT NULL,
               running INTEGER NOT NULL,
               metadata_json BLOB NOT NULL
             );
             CREATE INDEX IF NOT EXISTS session_index_activity
               ON session_index(deleted, closed, last_activity DESC);
             CREATE INDEX IF NOT EXISTS session_index_membership
               ON session_index(session_id, stream_id);
             CREATE INDEX IF NOT EXISTS session_index_filter
               ON session_index(deleted, category, project, provider, model);
             CREATE INDEX IF NOT EXISTS session_index_owner_activity
               ON session_index(owner_principal_id, deleted, closed, last_activity DESC);",
        )
        .map_err(map_sqlite)
}

fn upsert_sqlite(
    tx: &rusqlite::Transaction<'_>,
    record: &SessionIndexRecord,
) -> Result<(), AppendError> {
    let metadata = serde_json::to_vec(&record.metadata)
        .map_err(|error| AppendError::Corrupt(error.to_string()))?;
    tx.execute(
        "INSERT INTO session_index (
            stream_id,owner_principal_id,creation_source,title,created_at,last_activity,
            first_user_message_id,first_user_preview,cwd,git_remote,git_branch,git_commit,
            provider,model,category,project,parent_stream_id,parent_agent,
            owning_agent,closed,deleted,head_sequence,message_count,running,metadata_json,session_id
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26)
         ON CONFLICT(stream_id) DO UPDATE SET
            session_id=excluded.session_id,
            owner_principal_id=excluded.owner_principal_id,
            creation_source=excluded.creation_source,title=excluded.title,
            created_at=excluded.created_at,last_activity=excluded.last_activity,
            first_user_message_id=excluded.first_user_message_id,first_user_preview=excluded.first_user_preview,
            cwd=excluded.cwd,git_remote=excluded.git_remote,git_branch=excluded.git_branch,
            git_commit=excluded.git_commit,provider=excluded.provider,model=excluded.model,
            category=excluded.category,project=excluded.project,parent_stream_id=excluded.parent_stream_id,
            parent_agent=excluded.parent_agent,
            owning_agent=excluded.owning_agent,closed=excluded.closed,deleted=excluded.deleted,
            head_sequence=excluded.head_sequence,message_count=excluded.message_count,
            running=excluded.running,metadata_json=excluded.metadata_json",
        params![
            record.stream_id.to_string(),
            record.owner_principal_id.as_ref().map(|owner| owner.as_str()),
            record.creation_source,
            record.title,
            record.created_at,
            record.last_activity,
            record.first_user_message_id.as_ref().map(ToString::to_string),
            record.first_user_preview,
            record.cwd,
            record.git_remote,
            record.git_branch,
            record.git_commit,
            record.provider,
            record.model,
            record.category,
            record.project,
            record.parent_stream_id.as_ref().map(ToString::to_string),
            record.parent_agent,
            record.owning_agent,
            record.closed,
            record.deleted,
            i64::try_from(record.head_sequence)
                .map_err(|_| AppendError::Corrupt("head sequence exceeds SQLite integer".into()))?,
            i64::try_from(record.message_count)
                .map_err(|_| AppendError::Corrupt("message count exceeds SQLite integer".into()))?,
            record.running,
            metadata,
            record.session_id.as_str(),
        ],
    )
    .map_err(map_sqlite)?;
    Ok(())
}

fn load_sqlite_records(
    connection: &Connection,
    owner: Option<&zeroclaw_api::principal::PrincipalId>,
) -> Result<BTreeMap<String, SessionIndexRecord>, ReadError> {
    let table_exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_index')",
            [],
            |row| row.get(0),
        )
        .map_err(read_error)?;
    if !table_exists {
        return Ok(BTreeMap::new());
    }
    let mut sql = String::from(
        "SELECT stream_id,owner_principal_id,creation_source,title,created_at,last_activity,first_user_message_id,first_user_preview,cwd,git_remote,git_branch,git_commit,provider,model,category,project,parent_stream_id,parent_agent,owning_agent,closed,deleted,head_sequence,message_count,running,metadata_json,session_id FROM session_index",
    );
    if owner.is_some() {
        sql.push_str(" WHERE owner_principal_id=?1");
    }
    let mut statement = connection.prepare(&sql).map_err(read_error)?;
    let rows = statement
        .query_map(
            rusqlite::params_from_iter(owner.map(|owner| owner.as_str())),
            |row| {
                let metadata: Vec<u8> = row.get(24)?;
                let head: i64 = row.get(21)?;
                let message_count: i64 = row.get(22)?;
                let head_sequence = u64::try_from(head)
                    .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(21, head))?;
                let message_count = usize::try_from(message_count)
                    .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(22, message_count))?;
                Ok(SessionIndexRecord {
                    session_id: zeroclaw_api::session_events::SessionId::parse(
                        row.get::<_, String>(25)?,
                    )
                    .map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            25,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?,
                    stream_id: zeroclaw_api::session_events::SessionStreamId::parse(
                        row.get::<_, String>(0)?,
                    )
                    .map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?,
                    owner_principal_id: parse_optional(row.get(1)?),
                    creation_source: row.get(2)?,
                    title: row.get(3)?,
                    created_at: row.get(4)?,
                    last_activity: row.get(5)?,
                    first_user_message_id: parse_optional(row.get(6)?),
                    first_user_preview: row.get(7)?,
                    cwd: row.get(8)?,
                    git_remote: row.get(9)?,
                    git_branch: row.get(10)?,
                    git_commit: row.get(11)?,
                    provider: row.get(12)?,
                    model: row.get(13)?,
                    category: row.get(14)?,
                    project: row.get(15)?,
                    parent_stream_id: parse_optional(row.get(16)?),
                    parent_agent: row.get(17)?,
                    owning_agent: row.get(18)?,
                    closed: row.get(19)?,
                    deleted: row.get(20)?,
                    head_sequence,
                    message_count,
                    running: row.get(23)?,
                    metadata: serde_json::from_slice(&metadata).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            24,
                            rusqlite::types::Type::Blob,
                            Box::new(error),
                        )
                    })?,
                })
            },
        )
        .map_err(read_error)?;
    let mut out = BTreeMap::new();
    for row in rows {
        let record = row.map_err(read_error)?;
        out.insert(record.stream_id.to_string(), record);
    }
    Ok(out)
}

fn parse_optional<T>(value: Option<String>) -> Option<T>
where
    T: From<String>,
{
    value.map(T::from)
}

fn load_jsonl_records(path: &Path) -> Result<BTreeMap<String, SessionIndexRecord>, ReadError> {
    let bytes = match filesystem::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(ReadError::StorageUnavailable(error.to_string())),
    };
    let mut out = BTreeMap::new();
    for line in bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let record: SessionIndexRecord =
            serde_json::from_slice(line).map_err(|error| ReadError::Corrupt(error.to_string()))?;
        out.insert(record.stream_id.to_string(), record);
    }
    Ok(out)
}

fn map_sqlite(error: rusqlite::Error) -> AppendError {
    AppendError::StorageUnavailable(error.to_string())
}

fn read_error(error: rusqlite::Error) -> ReadError {
    match error {
        rusqlite::Error::FromSqlConversionFailure(..)
        | rusqlite::Error::IntegralValueOutOfRange(..)
        | rusqlite::Error::InvalidColumnType(..) => ReadError::Corrupt(error.to_string()),
        _ => ReadError::StorageUnavailable(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use zeroclaw_api::session_events::{SessionId, SessionStreamId};

    fn record(index: u8) -> SessionIndexRecord {
        SessionIndexRecord {
            session_id: SessionId::from(format!("session-{index}")),
            stream_id: SessionStreamId::from(format!("stream-{index}")),
            owner_principal_id: None,
            creation_source: Some("fixture".into()),
            title: Some(format!("Session {index}")),
            created_at: i64::from(index),
            last_activity: i64::from(index),
            first_user_message_id: None,
            first_user_preview: None,
            cwd: Some("/workspace".into()),
            git_remote: None,
            git_branch: None,
            git_commit: None,
            provider: Some("fixture".into()),
            model: Some("fixture-model".into()),
            category: Some("project".into()),
            project: Some("demo".into()),
            parent_stream_id: None,
            parent_agent: None,
            owning_agent: Some("agent".into()),
            closed: false,
            deleted: false,
            head_sequence: u64::from(index),
            message_count: usize::from(index),
            running: false,
            metadata: serde_json::json!({"session_kind":"standard"}),
        }
    }

    #[test]
    fn sqlite_index_round_trips_all_discovery_fields() {
        let directory = TempDir::new().expect("directory");
        replace(directory.path(), "sqlite", &[record(1)]).expect("write");
        let records = read_records(directory.path(), "sqlite", None).expect("read");
        assert_eq!(records, vec![record(1)]);
    }

    #[cfg(unix)]
    #[test]
    fn jsonl_index_replaces_atomically_and_round_trips() {
        let directory = TempDir::new().expect("directory");
        replace(directory.path(), "jsonl", &[record(1), record(2)]).expect("write");
        assert_eq!(
            read_records(directory.path(), "jsonl", None).expect("read"),
            vec![record(2), record(1)]
        );
        replace(directory.path(), "jsonl", &[record(2)]).expect("replace");
        assert_eq!(
            read_records(directory.path(), "jsonl", None).expect("read replacement"),
            vec![record(2)]
        );
    }
}
