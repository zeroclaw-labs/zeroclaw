//! Backend-native append-only ledger for model usage and cost records.
//!
//! The ledger follows the installation's selected session backend. It is kept
//! separate from the session index and event stream because cost rows are a
//! billing ledger, not replayable session state.

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, params};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

const JSONL_FILE: &str = "costs.jsonl";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Sqlite,
    Jsonl,
}

pub fn resolve_path(workspace_dir: &Path, session_backend: &str) -> Result<PathBuf> {
    resolve_storage(workspace_dir, session_backend).map(|(path, _)| path)
}

/// Resolve the ledger and its installation generation. The generation is a
/// cache key for ledger replacement, not an additional persisted identifier.
pub fn resolve_storage(workspace_dir: &Path, session_backend: &str) -> Result<(PathBuf, u64)> {
    let sessions = workspace_dir.join("sessions");
    let manifest = sessions.join("session-format.json");
    let (backend, generation) = if manifest.exists() {
        let value: serde_json::Value = serde_json::from_slice(
            &fs::read(&manifest).with_context(|| format!("read {}", manifest.display()))?,
        )?;
        let backend = match value.get("phase").and_then(serde_json::Value::as_str) {
            Some("ready") => match value.get("backend").and_then(serde_json::Value::as_str) {
                Some("sqlite") => Backend::Sqlite,
                Some("jsonl") => Backend::Jsonl,
                _ => bail!("session format manifest has no supported backend"),
            },
            Some(phase) => bail!("session format is not ready: {phase}"),
            None => bail!("session format manifest has no phase"),
        };
        let generation = value
            .get("generation")
            .and_then(serde_json::Value::as_u64)
            .context("session format manifest has no generation")?;
        (backend, generation)
    } else {
        // A tracker can precede lazy session-host initialization. Select the
        // configured backend immediately so its live handles keep the same
        // ledger when the installation manifest is published.
        let backend =
            match crate::session_events::installation::NativeBackend::parse(session_backend)? {
                crate::session_events::installation::NativeBackend::Sqlite => Backend::Sqlite,
                crate::session_events::installation::NativeBackend::Jsonl => Backend::Jsonl,
            };
        (backend, 0)
    };
    let path = match backend {
        Backend::Sqlite => sessions.join("session-events.db"),
        Backend::Jsonl => sessions.join("session-events-jsonl").join(JSONL_FILE),
    };
    Ok((path, generation))
}

pub struct CostLedger {
    path: PathBuf,
    backend: Backend,
}

pub enum AppendOutcome {
    Synced,
    AppendedButSyncFailed(anyhow::Error),
}

impl CostLedger {
    /// Open the native ledger without importing legacy data. Session
    /// installation owns migration ordering and archives the legacy source.
    pub fn open(path: &Path) -> Result<Self> {
        let backend = if path
            .file_name()
            .is_some_and(|name| name == "session-events.db")
        {
            Backend::Sqlite
        } else {
            Backend::Jsonl
        };
        Self::open_backend(path, backend)
    }

    pub fn open_for_backend(
        workspace_dir: &Path,
        backend: crate::session_events::installation::NativeBackend,
    ) -> Result<Self> {
        let (path, backend) = match backend {
            crate::session_events::installation::NativeBackend::Sqlite => (
                workspace_dir.join("sessions/session-events.db"),
                Backend::Sqlite,
            ),
            crate::session_events::installation::NativeBackend::Jsonl => (
                workspace_dir
                    .join("sessions/session-events-jsonl")
                    .join(JSONL_FILE),
                Backend::Jsonl,
            ),
        };
        Self::open_backend(&path, backend)
    }

    fn open_backend(path: &Path, backend: Backend) -> Result<Self> {
        let ledger = Self {
            path: path.to_path_buf(),
            backend,
        };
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
                let workspace = self.workspace_dir()?;
                // This also creates the canonical event schema and applies its
                // SQLite publication settings.
                crate::session_events::SqliteEventStore::open(workspace)
                    .map_err(|error| anyhow::Error::msg(error.to_string()))?;
                let conn = Connection::open(&self.path)?;
                conn.execute_batch(
                    "CREATE TABLE IF NOT EXISTS session_cost_records(
                       record_id TEXT PRIMARY KEY,
                       session_id TEXT,
                       agent_alias TEXT,
                       task_id TEXT,
                       model TEXT,
                       usage_timestamp TEXT,
                       input_tokens INTEGER,
                       output_tokens INTEGER,
                       cached_input_tokens INTEGER,
                       cache_creation_input_tokens INTEGER,
                       total_tokens INTEGER,
                       unpriced_tokens INTEGER,
                       cost_usd REAL,
                       pricing_available INTEGER,
                       record_json BLOB NOT NULL
                     );
                     CREATE INDEX IF NOT EXISTS session_cost_records_session
                       ON session_cost_records(session_id);
                     CREATE INDEX IF NOT EXISTS session_cost_records_timestamp
                       ON session_cost_records(usage_timestamp);",
                )?;
            }
        }
        Ok(())
    }

    /// Return the creation source recorded by the canonical native session
    /// stream. Legacy cost rows may carry a protocol wrapper (`gw_`/`rpc_`),
    /// but that wrapper is removed only when the upgraded session exists and
    /// its source agrees with the wrapper. User-chosen IDs that merely happen
    /// to start with the same text therefore remain lossless.
    fn canonical_session_sources(&self) -> Result<HashMap<String, String>> {
        let workspace = self.workspace_dir()?;
        let backend = match self.backend {
            Backend::Sqlite => crate::session_events::installation::NativeBackend::Sqlite,
            Backend::Jsonl => crate::session_events::installation::NativeBackend::Jsonl,
        };
        let streams = crate::session_events::installation::streams(&workspace, backend)
            .map_err(|error| anyhow::Error::msg(error.to_string()))?;
        let store: std::sync::Arc<dyn zeroclaw_api::session_events::SessionEventStore> =
            match backend {
                crate::session_events::installation::NativeBackend::Sqlite => std::sync::Arc::new(
                    crate::session_events::SqliteEventStore::open(&workspace)
                        .map_err(|error| anyhow::Error::msg(error.to_string()))?,
                ),
                crate::session_events::installation::NativeBackend::Jsonl => std::sync::Arc::new(
                    crate::session_events::JsonlEventStore::open(&workspace)
                        .map_err(|error| anyhow::Error::msg(error.to_string()))?,
                ),
            };
        let mut sources = HashMap::new();
        for stream in streams {
            let page = store
                .read_page(
                    &stream,
                    &zeroclaw_api::session_events::EventCursor::beginning(stream.clone()),
                    None,
                    256,
                )
                .map_err(|error| anyhow::Error::msg(error.to_string()))?;
            for event in page.events {
                let zeroclaw_api::session_events::EventData::SessionMetadataChanged {
                    field,
                    new_value_ref,
                } = event.body.data
                else {
                    continue;
                };
                if field != "creation_source" {
                    continue;
                }
                let zeroclaw_api::session_events::PayloadRead::Present(payload) = store
                    .read_payload(&new_value_ref.payload_id)
                    .map_err(|error| anyhow::Error::msg(error.to_string()))?
                else {
                    continue;
                };
                if let Ok(source) = serde_json::from_slice::<String>(&payload.body) {
                    let session = store
                        .session_id(&stream)
                        .map_err(|error| anyhow::Error::msg(error.to_string()))?;
                    sources.insert(session.to_string(), source);
                }
            }
        }
        Ok(sources)
    }

    /// Run under the installation upgrade fence, after all legacy session
    /// sources have been imported. Opening a ledger before lazy session-host
    /// initialization must not archive costs without that identity evidence.
    pub(crate) fn migrate_legacy(&self) -> Result<()> {
        let workspace = self.workspace_dir()?;
        let candidates = [
            workspace.join("state/costs.jsonl"),
            workspace.join(".zeroclaw/costs.db"),
        ];
        if !candidates
            .iter()
            .any(|source| source.exists() && source != &self.path)
        {
            return Ok(());
        }
        let canonical_sources = self.canonical_session_sources()?;
        for source in candidates {
            if !source.exists() || source == self.path {
                continue;
            }
            let bytes = fs::read(&source)
                .with_context(|| format!("read legacy cost ledger {}", source.display()))?;
            let mut records = Vec::new();
            let mut rejected_records = 0;
            let mut first_rejection = None;
            for (line_number, line) in bytes.split(|byte| *byte == b'\n').enumerate() {
                if !line.iter().all(u8::is_ascii_whitespace) {
                    for value in
                        serde_json::Deserializer::from_slice(line).into_iter::<serde_json::Value>()
                    {
                        let normalized = (|| -> Result<Vec<u8>> {
                            let mut value = value?;
                            let fields = value
                                .as_object_mut()
                                .context("legacy cost record is not an object")?;
                            fields
                                .get("id")
                                .and_then(serde_json::Value::as_str)
                                .filter(|id| !id.is_empty())
                                .context("legacy cost record has no id")?;
                            // Master's session_id is a tracker UUID. Only its
                            // conversation_id establishes actual session ownership.
                            fields.remove("session_id");
                            if let Some(session) = fields.remove("conversation_id") {
                                let session = match session {
                                    serde_json::Value::String(id) => {
                                        let stripped =
                                            crate::session_events::upgrade::session_id(&id)?;
                                        let expected_source = if id.starts_with("gw_") {
                                            Some("gateway")
                                        } else if id.starts_with("rpc_") {
                                            Some("rpc")
                                        } else {
                                            None
                                        };
                                        let resolved = expected_source
                                            .filter(|source| {
                                                !canonical_sources.contains_key(&id)
                                                    && canonical_sources
                                                        .get(stripped.as_str())
                                                        .is_some_and(|actual| actual == source)
                                            })
                                            .map(|_| stripped.to_string())
                                            .unwrap_or(id);
                                        serde_json::Value::String(resolved)
                                    }
                                    serde_json::Value::Null => serde_json::Value::Null,
                                    _ => {
                                        bail!("legacy cost conversation_id is not a string or null")
                                    }
                                };
                                fields.insert("session_id".into(), session);
                            }
                            Ok(serde_json::to_vec(&value)?)
                        })();
                        match normalized {
                            Ok(record) => records.push(record),
                            Err(error) => {
                                rejected_records += 1;
                                first_rejection
                                    .get_or_insert_with(|| (line_number + 1, error.to_string()));
                            }
                        }
                    }
                }
            }
            // The source remains the completion marker until it is archived.
            // Reuse record IDs to resume an interrupted import even when the
            // target already contains imported or newly recorded usage.
            self.import_records(&records)?;
            let backup = archive_legacy(&source)?;
            if let Some((line, error)) = first_rejection {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(serde_json::json!({
                            "backup": backup.display().to_string(),
                            "rejected_records": rejected_records,
                            "first_rejected_line": line,
                            "error": error,
                        })),
                    "Migrated readable legacy cost records; rejected data remains in the original backup"
                );
            }
            break;
        }
        Ok(())
    }

    pub fn read_records(&self) -> Result<Vec<Vec<u8>>> {
        match self.backend {
            Backend::Jsonl => {
                let file = File::open(&self.path)?;
                BufReader::new(file)
                    .lines()
                    .map(|line| line.map(|value| value.into_bytes()).map_err(Into::into))
                    .collect()
            }
            Backend::Sqlite => {
                let conn = Connection::open(&self.path)?;
                let mut statement =
                    conn.prepare("SELECT record_json FROM session_cost_records ORDER BY rowid")?;
                let rows = statement.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(Into::into)
            }
        }
    }

    pub fn import_records(&self, records: &[Vec<u8>]) -> Result<()> {
        let mut existing = self
            .read_records()?
            .into_iter()
            .filter_map(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
            .filter_map(|value| {
                value
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .collect::<HashSet<_>>();
        for raw in records {
            let id = serde_json::from_slice::<serde_json::Value>(raw)?
                .get("id")
                .and_then(serde_json::Value::as_str)
                .context("cost record has no id")?
                .to_owned();
            if existing.contains(&id) {
                continue;
            }
            match self.append(raw, File::sync_all)? {
                AppendOutcome::Synced => {}
                AppendOutcome::AppendedButSyncFailed(error) => return Err(error),
            }
            existing.insert(id);
        }
        Ok(())
    }

    pub fn append(
        &self,
        record_json: &[u8],
        sync_file: fn(&File) -> std::io::Result<()>,
    ) -> Result<AppendOutcome> {
        match self.backend {
            Backend::Jsonl => {
                let mut file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.path)
                    .with_context(|| format!("open {}", self.path.display()))?;
                file.write_all(record_json)?;
                file.write_all(b"\n")?;
                if let Err(error) = sync_file(&file).context("Failed to sync cost storage") {
                    return Ok(AppendOutcome::AppendedButSyncFailed(error));
                }
            }
            Backend::Sqlite => {
                let value: serde_json::Value = serde_json::from_slice(record_json)?;
                let record_id = value
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .context("cost record has no id")?;
                let usage = value.get("usage").cloned().unwrap_or_default();
                let text = |object: &serde_json::Value, key: &str| {
                    object
                        .get(key)
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                };
                let integer = |object: &serde_json::Value, key: &str| {
                    object.get(key).and_then(serde_json::Value::as_u64)
                };
                let cost = usage.get("cost_usd").and_then(serde_json::Value::as_f64);
                let pricing = usage
                    .get("pricing_available")
                    .and_then(serde_json::Value::as_bool)
                    .map(i64::from);
                let conn = Connection::open(&self.path)?;
                conn.execute(
                    "INSERT OR IGNORE INTO session_cost_records(
                       record_id, session_id, agent_alias, task_id,
                       model, usage_timestamp, input_tokens, output_tokens,
                       cached_input_tokens, cache_creation_input_tokens, total_tokens,
                       unpriced_tokens, cost_usd, pricing_available, record_json
                     ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
                    params![
                        record_id,
                        text(&value, "session_id"),
                        text(&value, "agent_alias"),
                        text(&value, "task_id"),
                        text(&usage, "model"),
                        text(&usage, "timestamp"),
                        integer(&usage, "input_tokens"),
                        integer(&usage, "output_tokens"),
                        integer(&usage, "cached_input_tokens"),
                        integer(&usage, "cache_creation_input_tokens"),
                        integer(&usage, "total_tokens"),
                        integer(&usage, "unpriced_tokens"),
                        cost,
                        pricing,
                        record_json,
                    ],
                )?;
            }
        }
        Ok(AppendOutcome::Synced)
    }

    fn workspace_dir(&self) -> Result<&Path> {
        match self.backend {
            Backend::Sqlite => self
                .path
                .parent()
                .and_then(Path::parent)
                .context("session database parent missing"),
            Backend::Jsonl => self
                .path
                .parent()
                .and_then(Path::parent)
                .and_then(Path::parent)
                .context("cost ledger workspace missing"),
        }
    }
}

fn archive_legacy(path: &Path) -> Result<PathBuf> {
    let mut backup = path.as_os_str().to_os_string();
    backup.push(".backup");
    let mut candidate = PathBuf::from(&backup);
    let mut index = 1;
    while candidate.exists() {
        candidate = PathBuf::from(format!("{}.{}", backup.to_string_lossy(), index));
        index += 1;
    }
    fs::rename(path, &candidate)?;
    Ok(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_events::{installation, open_event_store};
    use tempfile::TempDir;
    use zeroclaw_api::session_events::{
        AppendRequest, BranchId, CaptureMode, EventActor, EventCursor, EventData, SessionEvent,
        SessionStreamId,
    };

    fn seed_native_session(dir: &Path, backend: Backend, id: &str, source: &str) {
        let backend_name = match backend {
            Backend::Sqlite => "sqlite",
            Backend::Jsonl => "jsonl",
        };
        let stream = SessionStreamId::from_key(id.to_owned()).unwrap();
        let store = open_event_store(dir, backend_name).unwrap();
        let branch = BranchId::new();
        let mut started = SessionEvent::typed(
            stream,
            EventData::SessionStarted {
                session_id: zeroclaw_api::session_events::SessionId::from(id),
                owning_agent: "cost-test".into(),
                capture_mode: CaptureMode::Native,
                owner_principal_id: None,
            },
            EventActor::System {
                component: "cost-test".into(),
            },
        )
        .unwrap();
        started.branch_id = Some(branch.clone());
        let (mut source_event, source_payload) =
            installation::creation_source(stream, source).unwrap();
        source_event.branch_id = Some(branch);
        store
            .append_batch(AppendRequest {
                stream_id: stream,
                expected_head: EventCursor::beginning(
                    SessionStreamId::from_key(id.to_owned()).unwrap(),
                ),
                idempotency_key: format!("seed-{id}"),
                events: vec![started, source_event],
                payloads: vec![source_payload],
                erasure_reference_commitment: None,
            })
            .unwrap();
    }

    fn record(id: &str) -> Vec<u8> {
        serde_json::json!({
            "id": id,
            "usage": {
                "model": "test/model",
                "input_tokens": 1,
                "output_tokens": 1,
                "cached_input_tokens": 0,
                "cache_creation_input_tokens": 0,
                "total_tokens": 2,
                "cost_usd": 0.1,
                "pricing_available": true,
                "unpriced_tokens": 0,
                "timestamp": "2026-11-03T00:00:00Z"
            },
            "session_id": "session"
        })
        .to_string()
        .into_bytes()
    }

    fn legacy_record(id: &str, session_id: Option<&str>) -> Vec<u8> {
        let mut value: serde_json::Value = serde_json::from_slice(&record(id)).unwrap();
        value["session_id"] = "old-tracker".into();
        if let Some(session) = session_id {
            value["conversation_id"] = session.into();
        }
        serde_json::to_vec(&value).unwrap()
    }

    #[test]
    fn jsonl_ledger_round_trips_and_migrates_legacy_file() {
        let dir = TempDir::new().unwrap();
        let legacy = dir.path().join("state/costs.jsonl");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        let original = [
            legacy_record("a", None),
            legacy_record("b", Some("session")),
        ]
        .join(&b'\n');
        fs::write(&legacy, &original).unwrap();
        let path = dir.path().join("sessions/session-events-jsonl/costs.jsonl");
        let ledger = CostLedger::open(&path).unwrap();
        ledger.migrate_legacy().unwrap();
        let records = ledger.read_records().unwrap();
        assert_eq!(records.len(), 2);
        for (index, record) in records.iter().enumerate() {
            let value: serde_json::Value = serde_json::from_slice(record).unwrap();
            if index == 0 {
                assert!(value.get("session_id").is_none());
            } else {
                assert_eq!(value["session_id"], "session");
            }
            assert!(value.get("conversation_id").is_none());
            assert_eq!(value["usage"]["cost_usd"], 0.1);
        }
        assert!(!legacy.exists());
        assert_eq!(
            fs::read(dir.path().join("state/costs.jsonl.backup")).unwrap(),
            original
        );
        ledger.append(&record("c"), File::sync_all).unwrap();
        let records = ledger.read_records().unwrap();
        assert_eq!(records.len(), 3);
        let value: serde_json::Value = serde_json::from_slice(&records[2]).unwrap();
        assert_eq!(value["session_id"], "session");
    }

    #[test]
    fn opening_costs_before_session_upgrade_defers_legacy_import() {
        use crate::session_events::installation::NativeBackend;
        use crate::session_events::upgrade::{self, fixtures};
        use fixtures::session_backend::SessionBackend;
        use zeroclaw_api::model_provider::ChatMessage;

        for sqlite_source in [false, true] {
            for target in std::iter::once(NativeBackend::Sqlite)
                .chain(cfg!(unix).then_some(NativeBackend::Jsonl))
            {
                let dir = TempDir::new().unwrap();
                let source: Box<dyn SessionBackend> = if sqlite_source {
                    Box::new(fixtures::sqlite::SqliteSessionBackend::new(dir.path()).unwrap())
                } else {
                    Box::new(fixtures::session_store::SessionStore::new(dir.path()).unwrap())
                };
                for id in ["gw_abc", "rpc_def", "gw_rpc_project"] {
                    source
                        .rewrite_messages(id, &[ChatMessage::user("retained history")])
                        .unwrap();
                }
                drop(source);
                let legacy = dir.path().join("state/costs.jsonl");
                fs::create_dir_all(legacy.parent().unwrap()).unwrap();
                let original = [
                    legacy_record("gateway", Some("gw_abc")),
                    legacy_record("rpc", Some("rpc_def")),
                    legacy_record("nested", Some("gw_rpc_project")),
                    legacy_record("orphan", Some("gw_missing")),
                ]
                .join(&b'\n');
                fs::write(&legacy, &original).unwrap();

                // Gateway persistence can be disabled while costs are enabled.
                // Opening either public ledger entry point must leave legacy
                // costs untouched until the session importer supplies identity.
                let ledger = CostLedger::open_for_backend(dir.path(), target).unwrap();
                ledger.append(&record("live"), File::sync_all).unwrap();
                let reopened = CostLedger::open(ledger.path()).unwrap();
                assert_eq!(reopened.read_records().unwrap().len(), 1);
                assert_eq!(fs::read(&legacy).unwrap(), original);
                assert!(!legacy.with_extension("jsonl.backup").exists());

                upgrade::upgrade_installation(dir.path(), target, |_| "test-agent".into()).unwrap();
                let values: Vec<serde_json::Value> = ledger
                    .read_records()
                    .unwrap()
                    .iter()
                    .map(|raw| serde_json::from_slice(raw).unwrap())
                    .collect();
                assert_eq!(values.len(), 5);
                for (value, expected) in
                    values
                        .iter()
                        .zip(["session", "abc", "def", "rpc_project", "gw_missing"])
                {
                    assert_eq!(value["session_id"], expected);
                }
                assert!(!legacy.exists());
                assert_eq!(
                    fs::read(legacy.with_extension("jsonl.backup")).unwrap(),
                    original
                );
                upgrade::upgrade_installation(dir.path(), target, |_| "test-agent".into()).unwrap();
                assert_eq!(ledger.read_records().unwrap().len(), 5);
            }
        }
    }

    #[test]
    fn installation_migrates_readable_costs_and_preserves_damaged_source() {
        use crate::session_events::{installation::NativeBackend, upgrade};

        for backend in
            std::iter::once(NativeBackend::Sqlite).chain(cfg!(unix).then_some(NativeBackend::Jsonl))
        {
            let dir = TempDir::new().unwrap();
            // Simulate a prior import that persisted one record before stopping.
            let ledger = CostLedger::open_for_backend(dir.path(), backend).unwrap();
            ledger.append(&record("a"), File::sync_all).unwrap();
            let legacy = dir.path().join("state/costs.jsonl");
            fs::create_dir_all(legacy.parent().unwrap()).unwrap();
            let mut original = legacy_record("a", Some("gw_session"));
            original.extend_from_slice(b"\ninvalid json\nnull\n{\"id\":9}\n");
            original.extend(legacy_record("b", Some("rpc_session")));
            // A missing newline must not lose the complete record before a
            // crash-truncated suffix. The following line is still recoverable.
            original.extend_from_slice(b"{\"id\":\n");
            original.extend(legacy_record("c", None));
            original.extend_from_slice(b"\n{\"id\":\"truncated-\xff");
            fs::write(&legacy, &original).unwrap();

            upgrade::upgrade_installation(dir.path(), backend, |_| "test-agent".into()).unwrap();
            let ledger = CostLedger::open_for_backend(dir.path(), backend).unwrap();
            let values: Vec<serde_json::Value> = ledger
                .read_records()
                .unwrap()
                .iter()
                .map(|raw| serde_json::from_slice(raw).unwrap())
                .collect();
            assert_eq!(values.len(), 3);
            assert_eq!(values[0]["id"], "a");
            // Record `a` was already present in the native ledger, so the
            // idempotent import keeps its original canonical session ID.
            assert_eq!(values[0]["session_id"], "session");
            assert_eq!(values[1]["id"], "b");
            assert_eq!(values[1]["session_id"], "rpc_session");
            assert_eq!(values[2]["id"], "c");
            assert!(values[2].get("session_id").is_none());
            assert!(!legacy.exists());
            assert_eq!(
                fs::read(legacy.with_extension("jsonl.backup")).unwrap(),
                original
            );
            let manifest: serde_json::Value = serde_json::from_slice(
                &fs::read(dir.path().join("sessions/session-format.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(manifest["phase"], "ready");
            upgrade::upgrade_installation(dir.path(), backend, |_| "test-agent".into()).unwrap();
            assert_eq!(ledger.read_records().unwrap().len(), 3);
        }
    }

    #[test]
    fn sqlite_ledger_uses_a_separate_table() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("sessions/session-events.db");
        let ledger = CostLedger::open(&path).unwrap();
        ledger.append(&record("a"), File::sync_all).unwrap();
        assert_eq!(ledger.read_records().unwrap().len(), 1);
        let conn = Connection::open(path).unwrap();
        let table: String = conn
            .query_row(
                "SELECT name FROM sqlite_master WHERE type='table' AND name='session_cost_records'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(table, "session_cost_records");
        let session: String = conn
            .query_row("SELECT session_id FROM session_cost_records", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(session, "session");
        let mut statement = conn
            .prepare("PRAGMA table_info(session_cost_records)")
            .unwrap();
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            columns
                .iter()
                .filter(|name| name.ends_with("session_id"))
                .count(),
            1
        );
    }

    #[test]
    fn imported_records_are_idempotent_across_backends() {
        let dir = TempDir::new().unwrap();
        let source = CostLedger::open_for_backend(
            dir.path(),
            crate::session_events::installation::NativeBackend::Sqlite,
        )
        .unwrap();
        source.append(&record("a"), File::sync_all).unwrap();
        let target = CostLedger::open_for_backend(
            dir.path(),
            crate::session_events::installation::NativeBackend::Jsonl,
        )
        .unwrap();
        let records = source.read_records().unwrap();
        target.import_records(&records).unwrap();
        target.import_records(&records).unwrap();
        assert_eq!(target.read_records().unwrap(), records);
    }

    #[test]
    fn legacy_import_resumes_into_nonempty_backends_before_archiving() {
        for (backend, name) in [(Backend::Sqlite, "sqlite"), (Backend::Jsonl, "jsonl")] {
            for source_name in ["state/costs.jsonl", ".zeroclaw/costs.db"] {
                // A new native record, a partially imported source, and a
                // completed import interrupted immediately before archiving.
                for imported in 0..=2 {
                    let dir = TempDir::new().unwrap();
                    let path = resolve_path(dir.path(), name).unwrap();
                    let ledger = CostLedger::open_backend(&path, backend).unwrap();
                    ledger.append(&record("new"), File::sync_all).unwrap();
                    for id in ["a", "b"].into_iter().take(imported) {
                        ledger.append(&record(id), File::sync_all).unwrap();
                    }
                    drop(ledger);

                    let legacy = dir.path().join(source_name);
                    fs::create_dir_all(legacy.parent().unwrap()).unwrap();
                    let original = [
                        legacy_record("a", Some("session")),
                        legacy_record("b", Some("session")),
                    ]
                    .join(&b'\n');
                    fs::write(&legacy, &original).unwrap();

                    // Reopen twice to verify recovery and subsequent startup
                    // neither skip source records nor charge them twice.
                    for _ in 0..2 {
                        let ledger = CostLedger::open(&path).unwrap();
                        ledger.migrate_legacy().unwrap();
                        let records = ledger.read_records().unwrap();
                        assert_eq!(records.len(), 3);
                        let mut ids = Vec::new();
                        for raw in records {
                            let value: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                            ids.push(value["id"].as_str().unwrap().to_owned());
                            assert_eq!(value["session_id"], "session");
                            assert!(value.get("conversation_id").is_none());
                            assert_eq!(value["usage"]["cost_usd"], 0.1);
                        }
                        ids.sort();
                        assert_eq!(ids, ["a", "b", "new"]);
                    }
                    assert!(!legacy.exists());
                    assert_eq!(
                        fs::read(dir.path().join(format!("{source_name}.backup"))).unwrap(),
                        original
                    );
                }
            }
        }
    }

    #[test]
    fn failed_legacy_import_retains_source_and_resumes_without_duplicates() {
        let dir = TempDir::new().unwrap();
        let path = resolve_path(dir.path(), "sqlite").unwrap();
        CostLedger::open(&path).unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_import BEFORE INSERT ON session_cost_records
                 WHEN NEW.record_id='b' BEGIN SELECT RAISE(FAIL, 'injected storage failure'); END;",
        )
        .unwrap();
        let legacy = dir.path().join("state/costs.jsonl");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        let first = legacy_record("a", Some("session"));
        let second = legacy_record("b", Some("session"));
        let original = [first, second].join(&b'\n');
        fs::write(&legacy, &original).unwrap();

        for _ in 0..2 {
            let error = CostLedger::open(&path)
                .unwrap()
                .migrate_legacy()
                .err()
                .unwrap();
            assert!(error.to_string().contains("injected storage failure"));
            let imported: usize = conn
                .query_row("SELECT COUNT(*) FROM session_cost_records", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(imported, 1);
            assert_eq!(fs::read(&legacy).unwrap(), original);
            assert!(!dir.path().join("state/costs.jsonl.backup").exists());
        }

        conn.execute_batch("DROP TRIGGER reject_import").unwrap();
        let ledger = CostLedger::open(&path).unwrap();
        ledger.migrate_legacy().unwrap();
        let records = ledger.read_records().unwrap();
        assert_eq!(records.len(), 2);
        for (raw, id) in records.iter().zip(["a", "b"]) {
            let value: serde_json::Value = serde_json::from_slice(raw).unwrap();
            assert_eq!(value["id"], id);
        }
        assert!(!legacy.exists());
        assert_eq!(
            fs::read(dir.path().join("state/costs.jsonl.backup")).unwrap(),
            original
        );
    }

    #[test]
    fn legacy_cost_session_references_follow_transcript_id_normalization() {
        for (backend, name) in [(Backend::Sqlite, "sqlite"), (Backend::Jsonl, "jsonl")] {
            let dir = TempDir::new().unwrap();
            let path = resolve_path(dir.path(), name).unwrap();
            let ledger = CostLedger::open_backend(&path, backend).unwrap();
            // Prefix interpretation belongs exclusively to master migration.
            let mut native: serde_json::Value = serde_json::from_slice(&record("new")).unwrap();
            native["session_id"] = "gw_opaque".into();
            ledger
                .append(&serde_json::to_vec(&native).unwrap(), File::sync_all)
                .unwrap();
            seed_native_session(dir.path(), backend, "abc", "gateway");
            seed_native_session(dir.path(), backend, "def", "rpc");
            seed_native_session(dir.path(), backend, "rpc_literal", "gateway");
            seed_native_session(dir.path(), backend, "rpc_debug", "rpc");
            drop(ledger);
            let legacy = dir.path().join("state/costs.jsonl");
            fs::create_dir_all(legacy.parent().unwrap()).unwrap();
            fs::write(
                &legacy,
                [
                    legacy_record("a", Some("gw_abc")),
                    legacy_record("b", Some("rpc_def")),
                    legacy_record("c", Some("gw_rpc_literal")),
                    legacy_record("d", Some("rpc_debug")),
                ]
                .join(&b'\n'),
            )
            .unwrap();
            let ledger = CostLedger::open(&path).unwrap();
            ledger.migrate_legacy().unwrap();
            let records = ledger.read_records().unwrap();
            assert_eq!(records.len(), 5);
            for (raw, expected) in
                records
                    .iter()
                    .zip(["gw_opaque", "abc", "def", "rpc_literal", "rpc_debug"])
            {
                let value: serde_json::Value = serde_json::from_slice(raw).unwrap();
                assert_eq!(value["session_id"], expected);
            }
        }
    }

    #[test]
    fn sqlite_backend_migrates_legacy_jsonl_and_archives_it() {
        let dir = TempDir::new().unwrap();
        let legacy = dir.path().join("state/costs.jsonl");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(
            &legacy,
            [
                legacy_record("legacy", None),
                legacy_record("attributed", Some("session")),
            ]
            .join(&b'\n'),
        )
        .unwrap();
        let ledger = CostLedger::open_for_backend(
            dir.path(),
            crate::session_events::installation::NativeBackend::Sqlite,
        )
        .unwrap();
        ledger.migrate_legacy().unwrap();
        let records = ledger.read_records().unwrap();
        assert_eq!(records.len(), 2);
        let value: serde_json::Value = serde_json::from_slice(&records[0]).unwrap();
        assert!(value.get("session_id").is_none());
        assert_eq!(value["id"], "legacy");
        assert_eq!(value["usage"]["cost_usd"], 0.1);
        let value: serde_json::Value = serde_json::from_slice(&records[1]).unwrap();
        assert_eq!(value["session_id"], "session");
        assert!(value.get("conversation_id").is_none());
        let conn = Connection::open(ledger.path()).unwrap();
        let session: Option<String> = conn
            .query_row(
                "SELECT session_id FROM session_cost_records WHERE record_id='legacy'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(session.is_none());
        let session: String = conn
            .query_row(
                "SELECT session_id FROM session_cost_records WHERE record_id='attributed'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(session, "session");
        assert!(!legacy.exists());
        assert!(dir.path().join("state/costs.jsonl.backup").exists());
    }
}
