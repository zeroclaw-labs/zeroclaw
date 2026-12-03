//! Backend-native append-only usage and cost ledger.
//!
//! The ledger follows the selected session backend and keeps billing facts
//! separate from replayable events and the session discovery projection.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

const JSONL_FILE: &str = "costs.jsonl";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Sqlite,
    Jsonl,
}

impl Backend {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "sqlite" => Ok(Self::Sqlite),
            "jsonl" => Ok(Self::Jsonl),
            _ => bail!("unsupported session backend `{value}`"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CostRecord {
    pub id: String,
    pub session_id: String,
    pub agent_alias: Option<String>,
    pub model: String,
    pub timestamp: DateTime<Utc>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub total_tokens: u64,
    pub cost_usd: f64,
    pub pricing_available: bool,
}

pub struct CostLedger {
    path: PathBuf,
    backend: Backend,
}

impl CostLedger {
    pub fn open_for_backend(workspace_dir: &Path, backend: &str) -> Result<Self> {
        let backend = Backend::parse(backend)?;
        let path = match backend {
            Backend::Sqlite => workspace_dir.join("sessions/session-events.db"),
            Backend::Jsonl => workspace_dir
                .join("sessions/session-events-jsonl")
                .join(JSONL_FILE),
        };
        let ledger = Self { path, backend };
        ledger.initialize()?;
        Ok(ledger)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn initialize(&self) -> Result<()> {
        match self.backend {
            Backend::Jsonl => {
                if let Some(parent) = self.path.parent() {
                    fs::create_dir_all(parent)
                        .with_context(|| format!("create {}", parent.display()))?;
                }
                if !self.path.exists() {
                    File::create(&self.path)
                        .with_context(|| format!("create {}", self.path.display()))?
                        .sync_all()?;
                }
            }
            Backend::Sqlite => {
                let conn = Connection::open(&self.path)?;
                conn.execute_batch(
                    "CREATE TABLE IF NOT EXISTS session_cost_records(
                       record_id TEXT PRIMARY KEY,
                       session_id TEXT NOT NULL,
                       agent_alias TEXT,
                       model TEXT NOT NULL,
                       usage_timestamp TEXT NOT NULL,
                       input_tokens INTEGER NOT NULL,
                       output_tokens INTEGER NOT NULL,
                       cache_read_tokens INTEGER NOT NULL,
                       cache_creation_tokens INTEGER NOT NULL,
                       total_tokens INTEGER NOT NULL,
                       cost_usd REAL NOT NULL,
                       pricing_available INTEGER NOT NULL
                     );
                     CREATE INDEX IF NOT EXISTS session_cost_records_session
                       ON session_cost_records(session_id);
                     CREATE INDEX IF NOT EXISTS session_cost_records_timestamp
                       ON session_cost_records(usage_timestamp);
                     CREATE INDEX IF NOT EXISTS session_cost_records_model
                       ON session_cost_records(model);",
                )?;
            }
        }
        Ok(())
    }

    pub fn append(&self, record: &CostRecord) -> Result<()> {
        match self.backend {
            Backend::Jsonl => {
                let mut file = OpenOptions::new().append(true).open(&self.path)?;
                file.write_all(&serde_json::to_vec(record)?)?;
                file.write_all(b"\n")?;
                file.sync_all()?;
            }
            Backend::Sqlite => {
                let conn = Connection::open(&self.path)?;
                conn.execute(
                    "INSERT OR IGNORE INTO session_cost_records(
                       record_id,session_id,agent_alias,model,usage_timestamp,
                       input_tokens,output_tokens,cache_read_tokens,
                       cache_creation_tokens,total_tokens,cost_usd,pricing_available
                     ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
                    params![
                        record.id,
                        record.session_id,
                        record.agent_alias,
                        record.model,
                        record.timestamp.to_rfc3339(),
                        i64::try_from(record.input_tokens)?,
                        i64::try_from(record.output_tokens)?,
                        i64::try_from(record.cache_read_tokens)?,
                        i64::try_from(record.cache_creation_tokens)?,
                        i64::try_from(record.total_tokens)?,
                        record.cost_usd,
                        record.pricing_available,
                    ],
                )?;
            }
        }
        Ok(())
    }

    pub fn read_records(&self) -> Result<Vec<CostRecord>> {
        match self.backend {
            Backend::Jsonl => BufReader::new(File::open(&self.path)?)
                .lines()
                .map(|line| Ok(serde_json::from_str(&line?)?))
                .collect(),
            Backend::Sqlite => {
                let conn = Connection::open(&self.path)?;
                let mut statement = conn.prepare(
                    "SELECT record_id,session_id,agent_alias,model,usage_timestamp,
                     input_tokens,output_tokens,cache_read_tokens,cache_creation_tokens,
                     total_tokens,cost_usd,pricing_available
                     FROM session_cost_records ORDER BY usage_timestamp, rowid",
                )?;
                let rows = statement.query_map([], |row| {
                    let timestamp: String = row.get(4)?;
                    Ok(CostRecord {
                        id: row.get(0)?,
                        session_id: row.get(1)?,
                        agent_alias: row.get(2)?,
                        model: row.get(3)?,
                        timestamp: DateTime::parse_from_rfc3339(&timestamp)
                            .map(|value| value.with_timezone(&Utc))
                            .map_err(|error| {
                                rusqlite::Error::ToSqlConversionFailure(Box::new(error))
                            })?,
                        input_tokens: u64::try_from(row.get::<_, i64>(5)?).map_err(|error| {
                            rusqlite::Error::ToSqlConversionFailure(Box::new(error))
                        })?,
                        output_tokens: u64::try_from(row.get::<_, i64>(6)?).map_err(|error| {
                            rusqlite::Error::ToSqlConversionFailure(Box::new(error))
                        })?,
                        cache_read_tokens: u64::try_from(row.get::<_, i64>(7)?).map_err(
                            |error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)),
                        )?,
                        cache_creation_tokens: u64::try_from(row.get::<_, i64>(8)?).map_err(
                            |error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)),
                        )?,
                        total_tokens: u64::try_from(row.get::<_, i64>(9)?).map_err(|error| {
                            rusqlite::Error::ToSqlConversionFailure(Box::new(error))
                        })?,
                        cost_usd: row.get(10)?,
                        pricing_available: row.get(11)?,
                    })
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(Into::into)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn record() -> CostRecord {
        CostRecord {
            id: "cost-1".into(),
            session_id: "session-1".into(),
            agent_alias: Some("agent".into()),
            model: "provider/model".into(),
            timestamp: Utc::now(),
            input_tokens: 10,
            output_tokens: 4,
            cache_read_tokens: 3,
            cache_creation_tokens: 2,
            total_tokens: 14,
            cost_usd: 0.01,
            pricing_available: true,
        }
    }

    #[test]
    fn sqlite_ledger_is_idempotent_by_record_id() {
        let dir = TempDir::new().expect("dir");
        let ledger = CostLedger::open_for_backend(dir.path(), "sqlite").expect("open");
        let value = record();
        ledger.append(&value).expect("append");
        ledger.append(&value).expect("retry");
        assert_eq!(ledger.read_records().expect("read"), vec![value]);
    }

    #[cfg(unix)]
    #[test]
    fn jsonl_ledger_preserves_cache_dimensions() {
        let dir = TempDir::new().expect("dir");
        let ledger = CostLedger::open_for_backend(dir.path(), "jsonl").expect("open");
        let value = record();
        ledger.append(&value).expect("append");
        assert_eq!(ledger.read_records().expect("read"), vec![value]);
    }
}
