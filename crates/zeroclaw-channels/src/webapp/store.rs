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
pub const SCHEMA_VERSION: i64 = 2;

/// kv key holding the channel's message-retention window, in hours.
const RETENTION_KV_KEY: &str = "retention_hours";

/// Retention bounds in hours: minimum 1, maximum 168 (one week).
pub const RETENTION_MIN_HOURS: i64 = 1;
pub const RETENTION_MAX_HOURS: i64 = 168;
/// Window used when the setting was never written.
pub const RETENTION_DEFAULT_HOURS: i64 = 24;

/// Clamps a requested retention window into the server-side bounds.
pub fn clamp_retention_hours(hours: i64) -> i64 {
    hours.clamp(RETENTION_MIN_HOURS, RETENTION_MAX_HOURS)
}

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

CREATE TABLE IF NOT EXISTS push_subscriptions (
  device_id  TEXT PRIMARY KEY REFERENCES devices(id) ON DELETE CASCADE,
  endpoint   TEXT NOT NULL,
  p256dh     BLOB NOT NULL,
  auth       BLOB NOT NULL,
  created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS messages (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  user          TEXT NOT NULL,
  direction     TEXT NOT NULL CHECK (direction IN ('in','out')),
  body          TEXT NOT NULL,
  reaction      TEXT,
  client_msg_id TEXT,
  created_at    INTEGER NOT NULL,
  first_seen_at INTEGER,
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
pub struct PushSubscription {
    pub device_id: String,
    pub endpoint: String,
    pub p256dh: Vec<u8>,
    pub auth: Vec<u8>,
}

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
        self.migrate_first_seen_at()?;
        self.conn
            .execute(
                "INSERT INTO kv (key, value) VALUES ('schema_version', ?1)
                 ON CONFLICT(key) DO NOTHING",
                params![SCHEMA_VERSION.to_string()],
            )
            .context("failed to record webapp store schema version")?;
        Ok(())
    }

    /// Adds `messages.first_seen_at` to stores created before the column
    /// existed. Fresh stores get it from [`SCHEMA_SQL`]; this step is then a
    /// no-op, so migrating repeatedly is safe.
    fn migrate_first_seen_at(&self) -> Result<()> {
        let mut stmt = self
            .conn
            .prepare("PRAGMA table_info(messages)")
            .context("failed to inspect webapp messages columns")?;
        let columns = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("failed to read webapp messages columns")?;
        let has_column = columns.iter().any(|name| name == "first_seen_at");
        if !has_column {
            self.conn
                .execute("ALTER TABLE messages ADD COLUMN first_seen_at INTEGER", [])
                .context("failed to add webapp first_seen_at column")?;
        }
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

    // ── push subscriptions ────────────────────────────────────────

    /// Replace this device's subscription (one per device).
    pub fn replace_push_subscription(
        &self,
        device_id: &str,
        endpoint: &str,
        p256dh: &[u8],
        auth: &[u8],
    ) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO push_subscriptions (device_id, endpoint, p256dh, auth, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(device_id) DO UPDATE SET
                   endpoint = excluded.endpoint,
                   p256dh = excluded.p256dh,
                   auth = excluded.auth",
                params![device_id, endpoint, p256dh, auth, now_millis()],
            )
            .context("failed to store webapp push subscription")?;
        Ok(())
    }

    pub fn delete_push_subscription(&self, device_id: &str) -> Result<()> {
        self.conn
            .execute(
                "DELETE FROM push_subscriptions WHERE device_id = ?1",
                params![device_id],
            )
            .context("failed to delete webapp push subscription")?;
        Ok(())
    }

    /// Every live subscription of a user (revoked devices excluded).
    pub fn push_subscriptions_for_user(&self, user: &str) -> Result<Vec<PushSubscription>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT s.device_id, s.endpoint, s.p256dh, s.auth
                 FROM push_subscriptions s
                 JOIN devices d ON d.id = s.device_id
                 WHERE d.user = ?1 AND d.revoked_at IS NULL",
            )
            .context("failed to prepare webapp subscription query")?;
        let subs = stmt
            .query_map(params![user], |row| {
                Ok(PushSubscription {
                    device_id: row.get(0)?,
                    endpoint: row.get(1)?,
                    p256dh: row.get(2)?,
                    auth: row.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("failed to list webapp push subscriptions")?;
        Ok(subs)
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
    // ── retention ─────────────────────────────────────────────────

    /// The channel's retention window in hours: the stored setting clamped
    /// into bounds, or [`RETENTION_DEFAULT_HOURS`] when unset or unreadable.
    pub fn retention_hours(&self) -> Result<i64> {
        let stored = self.get_kv(RETENTION_KV_KEY)?;
        let hours = stored
            .as_deref()
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .and_then(|text| text.trim().parse::<i64>().ok());
        Ok(clamp_retention_hours(
            hours.unwrap_or(RETENTION_DEFAULT_HOURS),
        ))
    }

    /// Persists the retention window, clamped into the server-side bounds.
    pub fn set_retention_hours(&self, hours: i64) -> Result<()> {
        self.set_kv(
            RETENTION_KV_KEY,
            clamp_retention_hours(hours).to_string().as_bytes(),
        )
    }

    /// Starts the retention clock for messages delivered to a client: sets
    /// `first_seen_at` on first delivery only, so a later delivery never
    /// moves an already-set anchor. An empty slice is a no-op.
    pub fn mark_messages_seen(&self, message_ids: &[i64]) -> Result<()> {
        if message_ids.is_empty() {
            return Ok(());
        }
        let placeholders = std::iter::repeat_n("?", message_ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let mut stmt = self
            .conn
            .prepare(&format!(
                "UPDATE messages SET first_seen_at = ?1
                 WHERE first_seen_at IS NULL AND id IN ({placeholders})"
            ))
            .context("failed to prepare webapp first-seen update")?;
        let mut values: Vec<Box<dyn rusqlite::types::ToSql>> =
            Vec::with_capacity(message_ids.len() + 1);
        values.push(Box::new(now_millis()));
        values.extend(
            message_ids
                .iter()
                .copied()
                .map(|id| Box::new(id) as Box<dyn rusqlite::types::ToSql>),
        );
        let references: Vec<&dyn rusqlite::types::ToSql> =
            values.iter().map(|value| value.as_ref()).collect();
        stmt.execute(rusqlite::params_from_iter(references))
            .context("failed to mark webapp messages first-seen")?;
        Ok(())
    }

    /// Delete messages whose retention clock expired — rows whose
    /// `first_seen_at` is older than the configured window (their events
    /// cascade). Messages never delivered to any client (`first_seen_at`
    /// NULL) are kept: the clock starts at first delivery, so undelivered
    /// rows wait indefinitely.
    pub fn retain(&mut self) -> Result<()> {
        let cutoff = now_millis().saturating_sub(self.retention_hours()?.saturating_mul(3_600_000));
        self.conn
            .execute(
                "DELETE FROM messages WHERE first_seen_at IS NOT NULL AND first_seen_at < ?1",
                params![cutoff],
            )
            .context("failed to purge expired webapp messages")?;
        Ok(())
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

    fn first_seen_of(store: &Store, id: i64) -> Option<i64> {
        store
            .conn
            .query_row(
                "SELECT first_seen_at FROM messages WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .expect("query first_seen_at")
    }

    #[test]
    fn first_seen_anchor_is_set_once() {
        let (_dir, mut store) = temp_store();
        let (id, _) = store
            .insert_inbound_message("alex", "hi", "c1")
            .expect("insert");
        // Undelivered rows carry no anchor.
        assert_eq!(first_seen_of(&store, id), None);
        // First delivery anchors the row.
        store.mark_messages_seen(&[id]).expect("mark");
        assert!(first_seen_of(&store, id).is_some());
        // A later delivery never moves an already-set anchor.
        store
            .conn
            .execute(
                "UPDATE messages SET first_seen_at = 42 WHERE id = ?1",
                params![id],
            )
            .expect("sentinel");
        store.mark_messages_seen(&[id]).expect("re-mark");
        assert_eq!(first_seen_of(&store, id), Some(42));
        // Unknown ids and empty batches are harmless.
        store.mark_messages_seen(&[999_999]).expect("unknown id");
        store.mark_messages_seen(&[]).expect("empty batch");
    }

    #[test]
    fn retain_prunes_expired_anchors_and_keeps_undelivered_rows() {
        let (_dir, mut store) = temp_store();
        let (delivered, _) = store
            .insert_inbound_message("alex", "seen", "c1")
            .expect("delivered");
        let (never, _) = store
            .insert_inbound_message("alex", "never seen", "c2")
            .expect("never");
        // Core publishes an inbound message's sync event only after the
        // agent handoff; both rows stand in for delivered history here.
        store
            .publish_inbound_message("alex", delivered)
            .expect("publish");
        store
            .publish_inbound_message("alex", never)
            .expect("publish");
        // Both predate any window by created_at, but only the delivered one
        // has its clock started — and that clock expired long ago.
        store
            .conn
            .execute(
                "UPDATE messages SET created_at = 1, first_seen_at = 1 WHERE id = ?1",
                params![delivered],
            )
            .expect("age delivered");
        store
            .conn
            .execute(
                "UPDATE messages SET created_at = 1 WHERE id = ?1",
                params![never],
            )
            .expect("age undelivered");
        store.retain().expect("retain");
        let events = store.sync_events("alex", 0, 10).expect("sync");
        assert!(events.iter().all(|e| e.message_id != delivered));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].message_id, never);
    }

    #[test]
    fn retention_setting_round_trips_within_bounds() {
        let (_dir, store) = temp_store();
        // Unset: the documented default.
        assert_eq!(store.retention_hours().expect("default"), 24);
        assert_eq!(RETENTION_DEFAULT_HOURS, 24);
        // Round trip through the stored setting.
        store.set_retention_hours(72).expect("set");
        assert_eq!(store.retention_hours().expect("get"), 72);
        // Out-of-range writes clamp instead of being rejected.
        store.set_retention_hours(0).expect("set low");
        assert_eq!(store.retention_hours().expect("low"), RETENTION_MIN_HOURS);
        store.set_retention_hours(10_000).expect("set high");
        assert_eq!(store.retention_hours().expect("high"), RETENTION_MAX_HOURS);
        // Bounds themselves: min 1 h, max 168 h (one week).
        assert_eq!(RETENTION_MIN_HOURS, 1);
        assert_eq!(RETENTION_MAX_HOURS, 168);
        assert_eq!(clamp_retention_hours(i64::MIN), RETENTION_MIN_HOURS);
        assert_eq!(clamp_retention_hours(i64::MAX), RETENTION_MAX_HOURS);
        // An unreadable stored value falls back to the default.
        store
            .set_kv(RETENTION_KV_KEY, b"not-a-number")
            .expect("corrupt");
        assert_eq!(store.retention_hours().expect("fallback"), 24);
    }

    #[test]
    fn pre_migration_database_gains_first_seen_at_on_open() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("channels").join("webapp").join("old.db");
        // Build a pre-migration database by hand: the current schema minus
        // the first_seen_at column, plus one delivered-looking row. This is
        // what a store created before the column existed looks like.
        let old_schema = SCHEMA_SQL.replace("  first_seen_at INTEGER,\n", "");
        assert_ne!(old_schema, SCHEMA_SQL, "the fixture must lack the column");
        // Raw rusqlite does not create parent directories: make them the
        // way Store::open would.
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directories");
        let seeded_id = {
            let conn = Connection::open(&path).expect("open pre-migration db");
            conn.execute_batch(&old_schema).expect("old schema");
            conn.execute(
                "INSERT INTO messages (user, direction, body, created_at)
                 VALUES ('alex', 'in', 'ancient', 1)",
                [],
            )
            .expect("seed message");
            let id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO events (user, kind, message_id) VALUES ('alex', 'message', ?1)",
                params![id],
            )
            .expect("seed event");
            id
        }; // conn drops here: the file is closed before the reopen.
        // Reopen through the normal path: the migration must add the column.
        let mut store = Store::open(&path).expect("reopen migrated store");
        // The pre-existing row reads back with a NULL anchor ...
        assert_eq!(first_seen_of(&store, seeded_id), None);
        // ... anchor updates work on the migrated table ...
        store.mark_messages_seen(&[seeded_id]).expect("mark");
        assert!(first_seen_of(&store, seeded_id).is_some());
        // ... and prune works: an expired anchor deletes the row and its
        // cascaded event.
        store
            .conn
            .execute(
                "UPDATE messages SET first_seen_at = 1 WHERE id = ?1",
                params![seeded_id],
            )
            .expect("expire anchor");
        store.retain().expect("retain");
        assert!(store.sync_events("alex", 0, 10).expect("sync").is_empty());
        // Migrating again is a no-op, not an error.
        store.migrate().expect("second migrate");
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
