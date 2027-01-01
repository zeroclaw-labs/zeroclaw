//! SQLite storage for the webapp channel.
//!
//! One database file per alias (`<data_dir>/channels/webapp/<alias>.db`),
//! holding paired devices, one-time pairing codes, messages and the
//! `events` log open apps sync against. All SQL lives in this module;
//! nothing else in `webapp/` touches the connection.

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// Schema version recorded in `kv('schema_version')`.
pub const SCHEMA_VERSION: i64 = 1;

const SCHEMA_SQL: &str = r"
CREATE TABLE IF NOT EXISTS kv (
  key   TEXT PRIMARY KEY,
  value BLOB NOT NULL
);

CREATE TABLE IF NOT EXISTS devices (
  id           TEXT PRIMARY KEY,
  user         TEXT NOT NULL,
  name         TEXT NOT NULL,
  token_sha256 BLOB NOT NULL UNIQUE,
  created_at   INTEGER NOT NULL,
  last_seen_at INTEGER,
  revoked_at   INTEGER
);

CREATE TABLE IF NOT EXISTS pair_codes (
  code_sha256 BLOB PRIMARY KEY,
  user        TEXT NOT NULL,
  expires_at  INTEGER NOT NULL,
  used_at     INTEGER
);

CREATE TABLE IF NOT EXISTS messages (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  user          TEXT NOT NULL,
  direction     TEXT NOT NULL CHECK (direction IN ('in','out')),
  body          TEXT NOT NULL,
  reaction      TEXT,
  client_msg_id TEXT,
  created_at    INTEGER NOT NULL,
  UNIQUE (user, client_msg_id)
);

CREATE TABLE IF NOT EXISTS events (
  seq        INTEGER PRIMARY KEY AUTOINCREMENT,
  user       TEXT NOT NULL,
  kind       TEXT NOT NULL CHECK (kind IN ('message','reaction')),
  message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS events_user_seq ON events(user, seq);
CREATE UNIQUE INDEX IF NOT EXISTS events_message_msg ON events(message_id) WHERE kind = 'message';
";

/// Current unix time in milliseconds.
pub fn now_millis() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX)
}

#[derive(Debug, Clone)]
pub struct Device {
    pub id: String,
    pub user: String,
    pub name: String,
    pub created_at: i64,
    pub last_seen_at: Option<i64>,
    pub revoked_at: Option<i64>,
}

/// One `events` row joined with its message — the shape `/api/sync` serves.
#[derive(Debug, Clone)]
pub struct SyncEvent {
    pub seq: i64,
    pub kind: String,
    pub message_id: i64,
    pub direction: String,
    pub body: String,
    pub reaction: Option<String>,
    pub created_at: i64,
}

pub struct Store {
    conn: Connection,
}

impl Store {
    /// Path of the store named `name` (the alias unless pinned) inside
    /// `data_dir`.
    pub fn db_path(data_dir: &Path, name: &str) -> PathBuf {
        data_dir
            .join("channels")
            .join("webapp")
            .join(format!("{name}.db"))
    }

    /// Open (creating if needed) the store at `path`: parent directory mode
    /// 0700, database file mode 0600 (Unix), WAL mode, 5 s busy timeout and
    /// foreign keys on, then run the schema migration.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create directory {}", parent.display()))?;
            make_private_dir(parent)?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open webapp store {}", path.display()))?;
        make_private_file(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000; PRAGMA foreign_keys=ON;",
        )
        .context("failed to set webapp store pragmas")?;
        let store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&self) -> Result<()> {
        self.conn
            .execute_batch(SCHEMA_SQL)
            .context("failed to create webapp store schema")?;
        self.conn
            .execute(
                "INSERT INTO kv (key, value) VALUES ('schema_version', ?1)
                 ON CONFLICT(key) DO NOTHING",
                params![SCHEMA_VERSION.to_string()],
            )
            .context("failed to record webapp store schema version")?;
        Ok(())
    }

    /// Liveness probe for `health_check`: a trivial query that succeeds when
    /// the database is readable.
    pub fn ping(&self) -> bool {
        self.conn
            .query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
            .is_ok()
    }

    // ── kv ────────────────────────────────────────────────────────

    pub fn get_kv(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.conn
            .query_row("SELECT value FROM kv WHERE key = ?1", params![key], |row| {
                row.get::<_, Vec<u8>>(0)
            })
            .optional()
            .with_context(|| format!("failed to read webapp store key '{key}'"))
    }

    pub fn set_kv(&self, key: &str, value: &[u8]) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO kv (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )
            .with_context(|| format!("failed to write webapp store key '{key}'"))?;
        Ok(())
    }

    // ── devices ───────────────────────────────────────────────────

    pub fn create_device(&self, user: &str, name: &str, token_sha256: &[u8]) -> Result<String> {
        let id = Uuid::new_v4().to_string();
        self.conn
            .execute(
                "INSERT INTO devices (id, user, name, token_sha256, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, user, name, token_sha256, now_millis()],
            )
            .context("failed to insert webapp device")?;
        Ok(id)
    }

    /// The non-revoked device whose token hashes to `token_sha256`, if any.
    pub fn active_device_by_token(&self, token_sha256: &[u8]) -> Result<Option<Device>> {
        self.conn
            .query_row(
                "SELECT id, user, name, created_at, last_seen_at, revoked_at
                 FROM devices WHERE token_sha256 = ?1 AND revoked_at IS NULL",
                params![token_sha256],
                device_from_row,
            )
            .optional()
            .context("failed to look up webapp device")
    }

    /// The non-revoked device with id `id`, if any. Open streams re-check
    /// this each poll tick so revocation cuts them off.
    pub fn active_device_by_id(&self, id: &str) -> Result<Option<Device>> {
        self.conn
            .query_row(
                "SELECT id, user, name, created_at, last_seen_at, revoked_at
                 FROM devices WHERE id = ?1 AND revoked_at IS NULL",
                params![id],
                device_from_row,
            )
            .optional()
            .context("failed to look up webapp device")
    }

    pub fn touch_device_last_seen(&self, id: &str, now: i64) -> Result<()> {
        self.conn
            .execute(
                "UPDATE devices SET last_seen_at = ?2 WHERE id = ?1",
                params![id, now],
            )
            .context("failed to touch webapp device last_seen")?;
        Ok(())
    }

    /// Revoke a device. Returns whether a device was actually revoked.
    pub fn revoke_device(&self, id: &str) -> Result<bool> {
        let changed = self
            .conn
            .execute(
                "UPDATE devices SET revoked_at = ?2 WHERE id = ?1 AND revoked_at IS NULL",
                params![id, now_millis()],
            )
            .context("failed to revoke webapp device")?;
        Ok(changed > 0)
    }

    pub fn list_devices(&self) -> Result<Vec<Device>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, user, name, created_at, last_seen_at, revoked_at
                 FROM devices ORDER BY created_at ASC",
            )
            .context("failed to prepare webapp device list")?;
        let devices = stmt
            .query_map([], device_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("failed to list webapp devices")?;
        Ok(devices)
    }

    // ── pair codes ────────────────────────────────────────────────

    /// Store a pairing code (already SHA-256 hashed) and purge expired ones.
    pub fn insert_pair_code(&self, code_sha256: &[u8], user: &str, expires_at: i64) -> Result<()> {
        let now = now_millis();
        self.conn
            .execute("DELETE FROM pair_codes WHERE expires_at < ?1", params![now])
            .context("failed to purge expired webapp pair codes")?;
        self.conn
            .execute(
                "INSERT INTO pair_codes (code_sha256, user, expires_at) VALUES (?1, ?2, ?3)",
                params![code_sha256, user, expires_at],
            )
            .context("failed to insert webapp pair code")?;
        Ok(())
    }

    /// Claim a code for use. Returns the bound user when the code exists, is
    /// unexpired and unused; `None` otherwise. A code is single-use: the
    /// claim and the expiry check happen in one statement.
    pub fn redeem_pair_code(&self, code_sha256: &[u8], now: i64) -> Result<Option<String>> {
        let claimed = self
            .conn
            .execute(
                "UPDATE pair_codes SET used_at = ?2
                 WHERE code_sha256 = ?1 AND used_at IS NULL AND expires_at >= ?2",
                params![code_sha256, now],
            )
            .context("failed to redeem webapp pair code")?;
        if claimed == 0 {
            return Ok(None);
        }
        let user: String = self
            .conn
            .query_row(
                "SELECT user FROM pair_codes WHERE code_sha256 = ?1",
                params![code_sha256],
                |row| row.get(0),
            )
            .context("failed to read redeemed webapp pair code user")?;
        Ok(Some(user))
    }

    // ── messages ──────────────────────────────────────────────────

    /// Insert an inbound message row. Its `events` row is added later by
    /// `publish_inbound_message`, so a send that fails before reaching the
    /// agent never becomes visible to open clients.
    /// A repeated `client_msg_id` returns the existing id with `created =
    /// false` and inserts nothing.
    pub fn insert_inbound_message(
        &mut self,
        user: &str,
        body: &str,
        client_msg_id: &str,
    ) -> Result<(i64, bool)> {
        let tx = self
            .conn
            .transaction()
            .context("failed to begin webapp message transaction")?;
        if let Some(existing) = tx
            .query_row(
                "SELECT id FROM messages WHERE user = ?1 AND client_msg_id = ?2",
                params![user, client_msg_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .context("failed to check webapp client_msg_id")?
        {
            return Ok((existing, false));
        }
        tx.execute(
            "INSERT INTO messages (user, direction, body, client_msg_id, created_at)
             VALUES (?1, 'in', ?2, ?3, ?4)",
            params![user, body, client_msg_id, now_millis()],
        )
        .context("failed to insert inbound webapp message")?;
        let id = tx.last_insert_rowid();
        tx.commit()
            .context("failed to commit inbound webapp message")?;
        Ok((id, true))
    }

    /// Make an inserted inbound message visible to sync and live streams.
    /// Idempotent: a repeated call adds no second event, so a client retrying
    /// a send whose publish failed completes history without duplicates.
    pub fn publish_inbound_message(&mut self, user: &str, id: i64) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO events (user, kind, message_id)
             SELECT ?1, 'message', ?2
             WHERE NOT EXISTS (
                 SELECT 1 FROM events WHERE message_id = ?2 AND kind = 'message')",
            params![user, id],
        )
        .context("failed to insert webapp event")?;
        tx.commit()
            .context("failed to commit inbound webapp message publish")?;
        Ok(())
    }

    /// Insert an outbound message plus its `events` row in one transaction.
    pub fn insert_outbound_message(&mut self, user: &str, body: &str) -> Result<i64> {
        let tx = self
            .conn
            .transaction()
            .context("failed to begin webapp message transaction")?;
        tx.execute(
            "INSERT INTO messages (user, direction, body, created_at)
             VALUES (?1, 'out', ?2, ?3)",
            params![user, body, now_millis()],
        )
        .context("failed to insert outbound webapp message")?;
        let id = tx.last_insert_rowid();
        insert_event(&tx, user, "message", id)?;
        tx.commit()
            .context("failed to commit outbound webapp message")?;
        Ok(id)
    }

    /// Set or clear the reaction emoji of an **inbound** message and record a
    /// `reaction` event. Returns whether the message existed and was inbound.
    pub fn set_reaction(&mut self, message_id: i64, reaction: Option<&str>) -> Result<bool> {
        let tx = self
            .conn
            .transaction()
            .context("failed to begin webapp reaction transaction")?;
        let row: Option<(String, String)> = tx
            .query_row(
                "SELECT user, direction FROM messages WHERE id = ?1",
                params![message_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .context("failed to look up webapp message for reaction")?;
        let Some((user, direction)) = row else {
            return Ok(false);
        };
        if direction != "in" {
            return Ok(false);
        }
        tx.execute(
            "UPDATE messages SET reaction = ?2 WHERE id = ?1",
            params![message_id, reaction],
        )
        .context("failed to set webapp message reaction")?;
        insert_event(&tx, &user, "reaction", message_id)?;
        tx.commit().context("failed to commit webapp reaction")?;
        Ok(true)
    }

    /// Remove a stored inbound message and its events, so a send that never
    /// reached the agent can be retried under the same `client_msg_id`.
    pub fn delete_inbound_message(&mut self, id: i64) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM events WHERE message_id = ?1", params![id])
            .context("failed to delete webapp message events")?;
        tx.execute("DELETE FROM messages WHERE id = ?1", params![id])
            .context("failed to delete webapp message")?;
        tx.commit()
            .context("failed to commit webapp message delete")?;
        Ok(())
    }

    // ── events / sync ─────────────────────────────────────────────

    /// Events for one user after `after_seq`, oldest first, capped at `limit`.
    pub fn sync_events(&self, user: &str, after_seq: i64, limit: i64) -> Result<Vec<SyncEvent>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT e.seq, e.kind, m.id, m.direction, m.body,
                        m.reaction, m.created_at
                 FROM events e
                 JOIN messages m ON m.id = e.message_id
                 WHERE e.user = ?1 AND e.seq > ?2
                 ORDER BY e.seq ASC
                 LIMIT ?3",
            )
            .context("failed to prepare webapp sync query")?;
        let events = stmt
            .query_map(params![user, after_seq, limit], |row| {
                Ok(SyncEvent {
                    seq: row.get(0)?,
                    kind: row.get(1)?,
                    message_id: row.get(2)?,
                    direction: row.get(3)?,
                    body: row.get(4)?,
                    reaction: row.get(5)?,
                    created_at: row.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("failed to read webapp sync events")?;
        Ok(events)
    }

    /// Highest event seq written for a user (0 when none).
    pub fn latest_seq(&self, user: &str) -> Result<i64> {
        self.conn
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) FROM events WHERE user = ?1",
                params![user],
                |row| row.get(0),
            )
            .context("failed to read latest webapp event seq")
    }
}

fn insert_event(
    tx: &rusqlite::Transaction<'_>,
    user: &str,
    kind: &str,
    message_id: i64,
) -> Result<()> {
    tx.execute(
        "INSERT INTO events (user, kind, message_id) VALUES (?1, ?2, ?3)",
        params![user, kind, message_id],
    )
    .context("failed to insert webapp event")?;
    Ok(())
}

fn device_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Device> {
    Ok(Device {
        id: row.get(0)?,
        user: row.get(1)?,
        name: row.get(2)?,
        created_at: row.get(3)?,
        last_seen_at: row.get(4)?,
        revoked_at: row.get(5)?,
    })
}

#[cfg(unix)]
fn make_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("failed to chmod directory {}", dir.display()))?;
    Ok(())
}

#[cfg(unix)]
fn make_private_file(file: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to chmod file {}", file.display()))?;
    Ok(())
}

#[cfg(not(unix))]
fn make_private_dir(_dir: &Path) -> Result<()> {
    Ok(())
}

#[cfg(not(unix))]
fn make_private_file(_file: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("channels").join("webapp").join("test.db");
        let store = Store::open(&path).expect("store opens");
        (dir, store)
    }

    #[test]
    fn schema_creation_is_idempotent() {
        let (_dir, store) = temp_store();
        // A second migrate over the same connection must not fail.
        store.migrate().expect("second migrate");
        // And reopening the file keeps working.
        let path = _dir.path().join("channels").join("webapp").join("test.db");
        let reopened = Store::open(&path).expect("reopen");
        assert_eq!(reopened.latest_seq("nobody").expect("seq"), 0);
    }

    #[test]
    fn insert_message_writes_event_atomically() {
        let (_dir, mut store) = temp_store();
        let (id, created) = store
            .insert_inbound_message("alex", "hi", "c1")
            .expect("insert");
        assert!(created);
        // Nothing is visible until the handoff publishes the message.
        assert_eq!(store.sync_events("alex", 0, 10).expect("sync").len(), 0);
        store.publish_inbound_message("alex", id).expect("publish");
        let events = store.sync_events("alex", 0, 10).expect("sync");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].message_id, id);
        assert_eq!(events[0].kind, "message");
        // Republishing completes history without duplicating the event.
        store
            .publish_inbound_message("alex", id)
            .expect("republish");
        assert_eq!(store.sync_events("alex", 0, 10).expect("sync").len(), 1);
    }

    #[test]
    fn client_msg_id_is_idempotent() {
        let (_dir, mut store) = temp_store();
        let (first, created) = store
            .insert_inbound_message("alex", "hi", "same")
            .expect("first insert");
        assert!(created);
        let (second, created) = store
            .insert_inbound_message("alex", "hi", "same")
            .expect("replay insert");
        assert!(!created);
        assert_eq!(first, second);
        store
            .publish_inbound_message("alex", first)
            .expect("publish");
        // The replay added no event.
        assert_eq!(store.sync_events("alex", 0, 10).expect("sync").len(), 1);
    }

    #[test]
    fn reaction_targets_only_inbound_messages() {
        let (_dir, mut store) = temp_store();
        let (in_id, _) = store
            .insert_inbound_message("alex", "hi", "c1")
            .expect("inbound");
        let out_id = store
            .insert_outbound_message("alex", "yo")
            .expect("outbound");
        assert!(store.set_reaction(in_id, Some("🤔")).expect("set"));
        assert!(
            !store
                .set_reaction(out_id, Some("🤔"))
                .expect("set outbound")
        );
        assert!(!store.set_reaction(999_999, Some("🤔")).expect("unknown"));
        // set + the attempted invalid ones left exactly one reaction event.
        let events = store.sync_events("alex", 0, 10).expect("sync");
        assert_eq!(events.iter().filter(|e| e.kind == "reaction").count(), 1);
    }

    #[test]
    fn pair_code_expiry_and_single_use() {
        let (_dir, store) = temp_store();
        let sha = [7u8; 32];
        let issued = now_millis();
        store
            .insert_pair_code(&sha, "alex", issued + 60_000)
            .expect("insert code");
        // Expired: a redemption attempt far past expiry fails.
        assert!(
            store
                .redeem_pair_code(&sha, issued + 120_000)
                .expect("redeem expired")
                .is_none()
        );
        // Within validity: first redemption wins, second fails.
        let fresh = [9u8; 32];
        store
            .insert_pair_code(&fresh, "bo", issued + 60_000)
            .expect("insert");
        assert_eq!(
            store
                .redeem_pair_code(&fresh, issued)
                .expect("redeem")
                .as_deref(),
            Some("bo")
        );
        assert!(
            store
                .redeem_pair_code(&fresh, issued)
                .expect("redeem twice")
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn database_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, _store) = temp_store();
        let path = dir.path().join("channels").join("webapp").join("test.db");
        let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let dir_mode = std::fs::metadata(dir.path().join("channels").join("webapp"))
            .expect("stat dir")
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700);
    }
}
