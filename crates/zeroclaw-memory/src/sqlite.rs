use super::policy::PolicyEnforcer;
use super::traits::{
    ExportFilter, Memory, MemoryCategory, MemoryEntry, MemoryStats, RecallOptions, StoreOptions,
    is_recent_recall_query,
};
use super::vector;
use anyhow::Context;
use async_trait::async_trait;
use chrono::Local;
use parking_lot::{Mutex, RwLock};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc;
use std::sync::{Mutex as StdMutex, MutexGuard};
use std::thread;
use std::time::Duration;
use uuid::Uuid;
use zeroclaw_api::embedding::EmbeddingProvider;
use zeroclaw_api::memory_traits::PrincipalScope;
use zeroclaw_api::session_keys::sanitize_session_key;
use zeroclaw_config::schema::SearchMode;

/// Maximum allowed open timeout (seconds) to avoid unreasonable waits.
const SQLITE_OPEN_TIMEOUT_CAP_SECS: u64 = 300;
/// Maximum distinct terms in one FTS5 MATCH expression. Bounds the BM25
/// evaluation cost when a caller passes an unusually long recall query; the
/// query runs under the connection mutex and must not stall concurrent stores.
const MAX_FTS5_QUERY_TERMS: usize = 64;
static SQLITE_MEMORY_STARTUP_LOCK: StdMutex<()> = StdMutex::new(());

fn acquire_sqlite_startup_lock() -> MutexGuard<'static, ()> {
    SQLITE_MEMORY_STARTUP_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Whether an upsert may replace the provenance (`namespace`, `session_id`)
/// of the row that already holds the conflicting key.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ProvenanceGuard {
    /// Last writer wins, the historical `store`/`store_with_metadata` shape.
    Overwrite,
    /// Insert when the key is free and refresh only while the stored
    /// provenance still matches the write; otherwise leave the row alone.
    PreserveExisting,
}

#[derive(Clone)]
pub struct SqliteMemory {
    alias: String,
    conn: Arc<Mutex<Connection>>,
    snapshot_path: Option<Arc<Path>>,
    embedder: Arc<RwLock<Arc<dyn EmbeddingProvider>>>,
    vector_weight: f32,
    keyword_weight: f32,
    cache_max: usize,
    search_mode: SearchMode,
    /// Prepended to a recall query, never to stored content, before embedding.
    query_prefix: Option<String>,
    /// Whether session-scoped recall on the keyword-only path also returns
    /// durable global rows, as the vector path always does.
    keyword_global_reach: bool,
}

/// Runs a synchronous archive effect while retaining live policy authority.
/// Called only after SQLite admission; must not acquire storage or await.
pub type NamespaceAuthority = dyn Fn(&mut dyn FnMut(&[String])) + Send + Sync;

#[derive(Clone)]
enum NamespaceScope {
    Fixed(Vec<String>),
    Live(Arc<NamespaceAuthority>),
}

fn with_namespaces(
    scope: Option<&NamespaceScope>,
    effect: &mut impl FnMut(Option<&[String]>) -> anyhow::Result<Vec<MemoryEntry>>,
) -> anyhow::Result<Vec<MemoryEntry>> {
    match scope {
        None => effect(None),
        Some(NamespaceScope::Fixed(names)) => {
            if names.is_empty() {
                Ok(Vec::new())
            } else {
                effect(Some(names))
            }
        }
        Some(NamespaceScope::Live(authority)) => {
            let mut result = Err(anyhow::Error::msg("archive authority unavailable"));
            authority(&mut |names| {
                result = if names.is_empty() {
                    Ok(Vec::new())
                } else {
                    effect(Some(names))
                };
            });
            result
        }
    }
}

impl SqliteMemory {
    pub fn new(alias: &str, workspace_dir: &Path) -> anyhow::Result<Self> {
        Self::with_embedder(
            alias,
            workspace_dir,
            Arc::new(zeroclaw_providers::embedding::NoopEmbedding),
            0.7,
            0.3,
            10_000,
            None,
            SearchMode::default(),
        )
    }

    /// Like `new`, but stores data in `{db_name}.db` instead of `brain.db`.
    pub fn new_named(alias: &str, workspace_dir: &Path, db_name: &str) -> anyhow::Result<Self> {
        let db_path = workspace_dir.join("memory").join(format!("{db_name}.db"));
        let conn = Self::open_and_initialize(&db_path, None)?;
        Ok(Self {
            alias: alias.to_string(),
            conn: Arc::new(Mutex::new(conn)),
            snapshot_path: None,
            embedder: Arc::new(RwLock::new(Arc::new(
                zeroclaw_providers::embedding::NoopEmbedding,
            ))),
            vector_weight: 0.7,
            keyword_weight: 0.3,
            cache_max: 10_000,
            search_mode: SearchMode::default(),
            query_prefix: None,
            keyword_global_reach: false,
        })
    }

    pub fn with_embedder(
        alias: &str,
        workspace_dir: &Path,
        embedder: Arc<dyn EmbeddingProvider>,
        vector_weight: f32,
        keyword_weight: f32,
        cache_max: usize,
        open_timeout_secs: Option<u64>,
        search_mode: SearchMode,
    ) -> anyhow::Result<Self> {
        let db_path = workspace_dir.join("memory").join("brain.db");
        let conn = Self::open_and_initialize(&db_path, open_timeout_secs)?;

        Ok(Self {
            alias: alias.to_string(),
            conn: Arc::new(Mutex::new(conn)),
            snapshot_path: Some(super::snapshot::snapshot_path(workspace_dir).into()),
            embedder: Arc::new(RwLock::new(embedder)),
            vector_weight,
            keyword_weight,
            cache_max,
            search_mode,
            query_prefix: None,
            keyword_global_reach: false,
        })
    }

    /// Embed recall queries with `prefix` in front, for instruction-tuned
    /// embedding models that expect the query side to carry an instruction.
    /// Stored content is embedded unchanged.
    #[must_use]
    pub fn with_query_prefix(mut self, prefix: Option<String>) -> Self {
        self.query_prefix = prefix.filter(|prefix| !prefix.is_empty());
        self
    }

    /// Let session-scoped recall without a live vector stage return durable
    /// global rows (`core` and `daily` rows saved without a session) alongside
    /// the session's own rows. Off by default: keyword matching alone admits
    /// loosely related global rows, so callers that turn this on should pair
    /// it with a relevance gate on what they inject.
    #[must_use]
    pub fn with_keyword_global_reach(mut self, enabled: bool) -> Self {
        self.keyword_global_reach = enabled;
        self
    }

    /// Open and initialize a memory database using the canonical startup
    /// sequence shared by all writable SQLite entry points.
    pub(crate) fn open_and_initialize(
        db_path: &Path,
        open_timeout_secs: Option<u64>,
    ) -> anyhow::Result<Connection> {
        let _startup_guard = acquire_sqlite_startup_lock();
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let conn = Self::open_connection(db_path, open_timeout_secs)?;
        conn.execute_batch(
            // foreign_keys is OFF by default in SQLite and is a
            // per-connection PRAGMA, so the multi-agent migration's
            // `REFERENCES agents(id)` constraint would be unenforced
            // without this. Set it before any writes flow through.
            "PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous  = NORMAL;
             PRAGMA mmap_size    = 8388608;
             PRAGMA cache_size   = -2000;
             PRAGMA temp_store   = MEMORY;",
        )?;
        Self::init_schema(&conn)?;
        zeroclaw_config::schema::v2::migrate_sqlite_memory_to_v3(db_path, &conn)?;
        Self::init_schema(&conn)?;
        Ok(conn)
    }

    /// Open SQLite connection, optionally with a timeout (for locked/slow storage).
    fn open_connection(
        db_path: &Path,
        open_timeout_secs: Option<u64>,
    ) -> anyhow::Result<Connection> {
        let path_buf = db_path.to_path_buf();

        let conn = if let Some(secs) = open_timeout_secs {
            let capped = secs.min(SQLITE_OPEN_TIMEOUT_CAP_SECS);
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                let result = Connection::open(&path_buf);
                let _ = tx.send(result);
            });
            match rx.recv_timeout(Duration::from_secs(capped)) {
                Ok(Ok(c)) => c,
                Ok(Err(e)) => return Err(e).context("SQLite failed to open database"),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    anyhow::bail!("SQLite connection open timed out after {} seconds", capped);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    anyhow::bail!("SQLite open thread exited unexpectedly");
                }
            }
        } else {
            Connection::open(&path_buf).context("SQLite failed to open database")?
        };

        Ok(conn)
    }

    /// Initialize all tables: memories, FTS5, `embedding_cache`
    fn init_schema(conn: &Connection) -> anyhow::Result<()> {
        fn is_db_locked_error(e: &rusqlite::Error) -> bool {
            use rusqlite::ffi::ErrorCode;
            matches!(
                e,
                rusqlite::Error::SqliteFailure(err, _)
                    if matches!(err.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
            )
        }

        fn execute_batch_retry(conn: &Connection, sql: &str) -> Result<(), rusqlite::Error> {
            // SQLite can return "database is locked" during concurrent schema
            // initialization even though the operations are safe/idempotent.
            // Retry briefly instead of failing startup.
            let mut backoff = Duration::from_millis(10);
            let max_backoff = Duration::from_millis(250);
            let max_attempts: usize = 24; // Worst-case sleep is ~4.8s.

            for attempt in 1..=max_attempts {
                match conn.execute_batch(sql) {
                    Ok(()) => return Ok(()),
                    Err(e) if is_db_locked_error(&e) && attempt < max_attempts => {
                        std::thread::sleep(backoff);
                        backoff = (backoff * 2).min(max_backoff);
                    }
                    Err(e) => return Err(e),
                }
            }

            // Unreachable due to early-return above, but keep control-flow explicit.
            Ok(())
        }

        fn memories_has_column(conn: &Connection, name: &str) -> anyhow::Result<bool> {
            let mut stmt = conn.prepare("PRAGMA table_info(memories)")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let col_name: String = row.get(1)?;
                if col_name == name {
                    return Ok(true);
                }
            }
            Ok(false)
        }

        fn is_duplicate_column_error(e: &rusqlite::Error) -> bool {
            matches!(
                e,
                rusqlite::Error::SqliteFailure(_, Some(msg)) if msg.contains("duplicate column name")
            )
        }

        fn add_memories_column_if_missing(
            conn: &Connection,
            name: &str,
            alter_sql: &str,
        ) -> anyhow::Result<()> {
            if memories_has_column(conn, name)? {
                return Ok(());
            }

            match execute_batch_retry(conn, alter_sql) {
                Ok(()) => Ok(()),
                Err(e) if is_duplicate_column_error(&e) => Ok(()),
                Err(e) => Err(e)
                    .with_context(|| format!("SQLite migration failed adding memories.{name}")),
            }
        }

        execute_batch_retry(
            conn,
            "-- Core memories table. This is an intermediate shape; the V3
            -- migration in `zeroclaw_config::schema::v2::migrate_sqlite_memory_to_v3`
            -- rebuilds it with the `agent_id` column and a composite
            -- `UNIQUE (agent_id, key)` constraint immediately after init.
            CREATE TABLE IF NOT EXISTS memories (
                id          TEXT PRIMARY KEY,
                key         TEXT NOT NULL UNIQUE,
                content     TEXT NOT NULL,
                category    TEXT NOT NULL DEFAULT 'core',
                embedding   BLOB,
                created_at  TEXT NOT NULL,
                updated_at  TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_memories_category ON memories(category);
            CREATE INDEX IF NOT EXISTS idx_memories_key ON memories(key);

            -- FTS5 full-text search (BM25 scoring)
            CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
                key, content, content=memories, content_rowid=rowid
            );

            -- FTS5 triggers: keep in sync with memories table
            CREATE TRIGGER IF NOT EXISTS memories_ai AFTER INSERT ON memories BEGIN
                INSERT INTO memories_fts(rowid, key, content)
                VALUES (new.rowid, new.key, new.content);
            END;
            CREATE TRIGGER IF NOT EXISTS memories_ad AFTER DELETE ON memories BEGIN
                INSERT INTO memories_fts(memories_fts, rowid, key, content)
                VALUES ('delete', old.rowid, old.key, old.content);
            END;
            CREATE TRIGGER IF NOT EXISTS memories_au AFTER UPDATE ON memories BEGIN
                INSERT INTO memories_fts(memories_fts, rowid, key, content)
                VALUES ('delete', old.rowid, old.key, old.content);
                INSERT INTO memories_fts(rowid, key, content)
                VALUES (new.rowid, new.key, new.content);
            END;

            -- Embedding cache with LRU eviction
            CREATE TABLE IF NOT EXISTS embedding_cache (
                content_hash TEXT PRIMARY KEY,
                embedding    BLOB NOT NULL,
                created_at   TEXT NOT NULL,
                accessed_at  TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_cache_accessed ON embedding_cache(accessed_at);

            -- Store-level metadata (e.g. the embedding identity that produced
            -- the stored vectors). Sits beside schema_version, which is keyed
            -- by component with an INTEGER version and can't carry strings.
            CREATE TABLE IF NOT EXISTS memory_meta (
                key   TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );",
        )
        .with_context(|| "SQLite init_schema failed: CREATE base schema")?;

        add_memories_column_if_missing(
            conn,
            "session_id",
            "ALTER TABLE memories ADD COLUMN session_id TEXT;",
        )?;
        execute_batch_retry(
            conn,
            "CREATE INDEX IF NOT EXISTS idx_memories_session ON memories(session_id);",
        )
        .with_context(|| "SQLite init_schema failed: CREATE INDEX idx_memories_session")?;

        add_memories_column_if_missing(
            conn,
            "namespace",
            "ALTER TABLE memories ADD COLUMN namespace TEXT DEFAULT 'default';",
        )?;
        execute_batch_retry(
            conn,
            "CREATE INDEX IF NOT EXISTS idx_memories_namespace ON memories(namespace);",
        )
        .with_context(|| "SQLite init_schema failed: CREATE INDEX idx_memories_namespace")?;

        add_memories_column_if_missing(
            conn,
            "importance",
            "ALTER TABLE memories ADD COLUMN importance REAL DEFAULT 0.5;",
        )?;

        add_memories_column_if_missing(
            conn,
            "superseded_by",
            "ALTER TABLE memories ADD COLUMN superseded_by TEXT;",
        )?;
        add_memories_column_if_missing(conn, "kind", "ALTER TABLE memories ADD COLUMN kind TEXT;")?;
        add_memories_column_if_missing(
            conn,
            "pinned",
            "ALTER TABLE memories ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;",
        )?;
        add_memories_column_if_missing(
            conn,
            "tenant_id",
            "ALTER TABLE memories ADD COLUMN tenant_id TEXT;",
        )?;

        // Private principal memory (RFC 7141): NULL marks the shared/legacy
        // plane; an owned row is reachable only through the
        // *_for_principal operations.
        add_memories_column_if_missing(
            conn,
            "principal_id",
            "ALTER TABLE memories ADD COLUMN principal_id TEXT;",
        )?;
        execute_batch_retry(
            conn,
            "CREATE INDEX IF NOT EXISTS idx_memories_principal ON memories(principal_id);",
        )
        .with_context(|| "SQLite init_schema failed: CREATE INDEX idx_memories_principal")?;
        execute_batch_retry(
            conn,
            "CREATE INDEX IF NOT EXISTS idx_memories_namespace_category ON memories(namespace, category);",
        )
        .with_context(|| "SQLite init_schema failed: CREATE INDEX idx_memories_namespace_category")?;

        Self::migrate_session_ids_to_sanitized(conn)?;

        Ok(())
    }

    fn migrate_session_ids_to_sanitized(conn: &Connection) -> anyhow::Result<()> {
        let distinct: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT DISTINCT session_id FROM memories WHERE session_id IS NOT NULL")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };

        let mut update =
            conn.prepare("UPDATE memories SET session_id = ?1 WHERE session_id = ?2")?;
        let mut rewritten = 0usize;
        for old in &distinct {
            let new = sanitize_session_key(old);
            if new != *old {
                update.execute(params![new, old])?;
                rewritten += 1;
            }
        }

        if rewritten > 0 {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({"rewritten": rewritten})),
                "Normalized session_id values in memories table to sanitized form"
            );
        }

        Ok(())
    }

    fn scope_count(
        conn: &Connection,
        namespace: Option<&str>,
        category: Option<&str>,
    ) -> anyhow::Result<u64> {
        let count = match (namespace, category) {
            (Some(ns), Some(cat)) => conn.query_row(
                "SELECT COUNT(*) FROM memories WHERE namespace = ?1 AND category = ?2 AND superseded_by IS NULL",
                params![ns, cat],
                |row| row.get::<_, u64>(0),
            )?,
            (Some(ns), None) => conn.query_row(
                "SELECT COUNT(*) FROM memories WHERE namespace = ?1 AND superseded_by IS NULL",
                params![ns],
                |row| row.get::<_, u64>(0),
            )?,
            (None, Some(cat)) => conn.query_row(
                "SELECT COUNT(*) FROM memories WHERE category = ?1 AND superseded_by IS NULL",
                params![cat],
                |row| row.get::<_, u64>(0),
            )?,
            (None, None) => conn.query_row(
                "SELECT COUNT(*) FROM memories WHERE superseded_by IS NULL",
                [],
                |row| row.get::<_, u64>(0),
            )?,
        };
        Ok(count)
    }

    // Take the write lock before reading the old row. Another writer may have
    // moved it or filled the target scope while we computed the embedding.
    // An active row keeps its slot in each unchanged scope even if the limit
    // has since been lowered below the current count.
    fn begin_checked_store<'a>(
        conn: &'a Connection,
        policy: Option<&PolicyEnforcer>,
        agent_id: Option<&str>,
        physical_key: &str,
        key: &str,
        namespace: &str,
        category: &str,
    ) -> anyhow::Result<Option<Transaction<'a>>> {
        let Some(policy) = policy else {
            return Ok(None);
        };
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let (same_namespace, same_category) = tx
            .query_row(
                "SELECT namespace IS ?3, category IS ?4 FROM memories
                 WHERE agent_id = COALESCE(?1, (SELECT id FROM agents WHERE alias = 'default' LIMIT 1))
                   AND key = ?2 AND superseded_by IS NULL",
                params![agent_id, physical_key, namespace, category],
                |row| Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?)),
            )
            .optional()?
            .unwrap_or_default();
        if policy.limits_namespaces() && !same_namespace {
            let count = Self::scope_count(&tx, Some(namespace), None)?;
            policy
                .check_namespace_limit(usize::try_from(count)?)
                .map_err(|e| e.store_error(key, namespace))?;
        }
        if policy.limits_categories() && !same_category {
            let count = Self::scope_count(&tx, None, Some(category))?;
            policy
                .check_category_limit(usize::try_from(count)?)
                .map_err(|e| e.store_error(key, namespace))?;
        }
        Ok(Some(tx))
    }

    async fn store_row_with_metadata(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        options: StoreOptions,
        agent_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let stored = self
            .upsert_row_with_metadata(
                key,
                content,
                category,
                session_id,
                options,
                agent_id,
                ProvenanceGuard::Overwrite,
            )
            .await?;
        // An Overwrite upsert only fails to write when the key is held by a
        // private-plane row (the `principal_id IS NULL` guard on the shared
        // upsert). Surface that as an error rather than a silent no-op so a
        // shared-plane write can never quietly collide with private memory.
        if !stored {
            anyhow::bail!(
                "memory key {key:?} is held by a private-plane row; the shared plane \
                 cannot overwrite it"
            );
        }
        Ok(())
    }

    /// Shared upsert for every metadata-carrying write. `guard` decides
    /// whether a conflicting row may have its provenance replaced; the
    /// predicate lives in the same statement as the write so no caller can
    /// reopen a check/use race around it. Reports whether a row was inserted
    /// or refreshed.
    async fn upsert_row_with_metadata(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        options: StoreOptions,
        agent_id: Option<&str>,
        guard: ProvenanceGuard,
    ) -> anyhow::Result<bool> {
        let embedding_bytes = match self.get_or_compute_embedding(content).await {
            Ok(emb) => emb.map(|emb| vector::vec_to_bytes(&emb)),
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "key": key,
                            "error": format!("{e}"),
                        })),
                    "memory store: embedding failed; persisting row without a vector \
                     (run `zeroclaw memory reindex` to backfill once the embedder recovers)"
                );
                None
            }
        };

        let conn = self.conn.clone();
        let key = key.to_string();
        let content = content.to_string();
        let sid = session_id.map(String::from);
        let ns = options.namespace.unwrap_or_else(|| "default".to_string());
        let imp = options.importance.unwrap_or(0.5);
        let kind = options
            .kind
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let pinned = i64::from(options.pinned);
        let tenant_id = options.tenant_id;
        let aid = agent_id.map(String::from);

        let policy = PolicyEnforcer::current_store();
        tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
            let conn = conn.lock();
            let now = Local::now().to_rfc3339();
            let cat = Self::category_to_str(&category);
            let id = Uuid::new_v4().to_string();

            // Shared-plane writes never touch a private row: the reserved
            // physical-key prefix is refused outright, and the upsert only
            // updates a row that has no principal owner and is not superseded,
            // so a zero-row outcome means the key is held by the private plane
            // or by history and is refused rather than reported as stored.
            if key.starts_with(Self::PRIVATE_KEY_PREFIX) {
                anyhow::bail!(
                    "memory keys beginning with {:?} are reserved for private principal memory",
                    Self::PRIVATE_KEY_PREFIX
                );
            }
            let tx = Self::begin_checked_store(
                &conn,
                policy.as_deref(),
                aid.as_deref(),
                &key,
                &key,
                &ns,
                &cat,
            )?;
            let mut sql = "INSERT INTO memories (
                    id, key, content, category, embedding, created_at, updated_at,
                    session_id, namespace, importance, agent_id, kind, pinned, tenant_id
                 )
                 VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                    COALESCE(?11, (SELECT id FROM agents WHERE alias = 'default' LIMIT 1)),
                    ?12, ?13, ?14
                 )
                 ON CONFLICT(agent_id, key) DO UPDATE SET
                    content = excluded.content,
                    category = excluded.category,
                    embedding = excluded.embedding,
                    updated_at = excluded.updated_at,
                    session_id = excluded.session_id,
                    namespace = excluded.namespace,
                    importance = excluded.importance,
                    kind = excluded.kind,
                    pinned = excluded.pinned,
                    tenant_id = excluded.tenant_id
                 WHERE memories.principal_id IS NULL AND memories.superseded_by IS NULL"
                .to_string();
            if guard == ProvenanceGuard::PreserveExisting {
                sql.push_str(
                    " AND memories.namespace = excluded.namespace
                        AND memories.session_id IS excluded.session_id",
                );
            }

            let affected = conn.execute(
                &sql,
                params![
                    id,
                    key,
                    content,
                    cat,
                    embedding_bytes,
                    now,
                    now,
                    sid,
                    ns,
                    imp,
                    aid,
                    kind,
                    pinned,
                    tenant_id
                ],
            )?;
            if guard != ProvenanceGuard::PreserveExisting && affected == 0 {
                anyhow::bail!("cannot overwrite a private or superseded memory; use a new key");
            }
            if let Some(tx) = tx {
                tx.commit()?;
            }
            Ok(affected > 0)
        })
        .await?
    }

    // Each caller limits the DELETE to its own scope. Recovery depends on
    // whether the entire store is empty, regardless of who removed the last row.
    async fn delete_memories(
        &self,
        delete: impl FnOnce(&rusqlite::Transaction<'_>) -> rusqlite::Result<usize> + Send + 'static,
    ) -> anyhow::Result<usize> {
        let conn = self.conn.clone();
        let snapshot_path = self.snapshot_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = conn.lock();
            let tx = conn.transaction()?;
            let affected = delete(&tx)?;
            if affected > 0
                && let Some(path) = snapshot_path
            {
                super::snapshot::record_clear_if_empty(&tx, &path)?;
            }
            tx.commit()?;
            Ok(affected)
        })
        .await?
    }

    /// `created_at` keeps the offset of the host that wrote it, so recall
    /// bounds are compared as instants rather than as text. Values SQLite
    /// cannot parse keep the text comparison.
    fn created_at_bound_sql(op: &str, idx: usize) -> String {
        format!(
            " AND COALESCE(julianday(m.created_at) {op} julianday(?{idx}), m.created_at {op} ?{idx})"
        )
    }

    fn category_to_str(cat: &MemoryCategory) -> String {
        match cat {
            MemoryCategory::Core => "core".into(),
            MemoryCategory::Daily => "daily".into(),
            MemoryCategory::Conversation => "conversation".into(),
            MemoryCategory::Custom(name) => name.clone(),
        }
    }

    fn str_to_category(s: &str) -> MemoryCategory {
        match s {
            "core" => MemoryCategory::Core,
            "daily" => MemoryCategory::Daily,
            "conversation" => MemoryCategory::Conversation,
            other => MemoryCategory::Custom(other.to_string()),
        }
    }

    /// The categories whose session-NULL rows are durable global knowledge
    /// (see [`Self::is_durable_global_row`]). Single source of truth for
    /// the carve-out: the SQL predicate in [`Self::vector_search`] derives
    /// its bind parameters from this slice via `category_to_str`, so the
    /// set is never spelled twice.
    const DURABLE_GLOBAL_CATEGORIES: [MemoryCategory; 2] =
        [MemoryCategory::Core, MemoryCategory::Daily];

    /// Whether a row is durable global knowledge: a `core`/`daily` row with
    /// no session binding is long-term knowledge meant to be recallable
    /// from any session, not a per-session artifact. Rows that DO carry a
    /// session binding (consolidation keeps a survivor's `session_id` even
    /// on `core` rows) stay session-scoped, as do `conversation` and custom
    /// categories.
    fn is_durable_global_row(category: &MemoryCategory, session_id: Option<&str>) -> bool {
        session_id.is_none() && Self::DURABLE_GLOBAL_CATEGORIES.contains(category)
    }

    fn decode_kind(raw: Option<String>) -> Option<super::traits::MemoryKind> {
        raw.and_then(|kind| serde_json::from_str(&kind).ok())
    }

    /// Deterministic content hash for embedding cache.
    /// Uses SHA-256 (truncated) instead of DefaultHasher, which is
    /// explicitly documented as unstable across Rust versions.
    fn content_hash(text: &str) -> String {
        use sha2::{Digest, Sha256};
        let hash = Sha256::digest(text.as_bytes());
        // First 8 bytes → 16 hex chars, matching previous format length
        format!(
            "{:016x}",
            u64::from_be_bytes(
                hash[..8]
                    .try_into()
                    .expect("SHA-256 always produces >= 8 bytes")
            )
        )
    }

    /// Provide access to the connection for advanced queries (e.g. retrieval pipeline).
    pub fn connection(&self) -> &Arc<Mutex<Connection>> {
        &self.conn
    }

    pub fn stored_embedding_identity(
        &self,
    ) -> anyhow::Result<Option<zeroclaw_api::embedding::EmbeddingIdentity>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT key, value FROM memory_meta WHERE key IN \
             ('embedding_provider', 'embedding_model', 'embedding_dimensions')",
        )?;
        let mut provider = None;
        let mut model = None;
        let mut dimensions = None;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            let value: String = row.get(1)?;
            match key.as_str() {
                "embedding_provider" => provider = Some(value),
                "embedding_model" => model = Some(value),
                "embedding_dimensions" => dimensions = value.parse::<usize>().ok(),
                _ => {}
            }
        }
        Ok(match (provider, model, dimensions) {
            (Some(provider), Some(model), Some(dimensions)) => {
                Some(zeroclaw_api::embedding::EmbeddingIdentity {
                    provider,
                    model,
                    dimensions,
                })
            }
            _ => None,
        })
    }

    /// Record `identity` in `memory_meta` without touching any vectors.
    /// Used to adopt the current identity on stores that predate identity
    /// tracking, and after a match check confirms nothing changed.
    pub fn record_embedding_identity(
        &self,
        identity: &zeroclaw_api::embedding::EmbeddingIdentity,
    ) -> anyhow::Result<()> {
        let conn = self.conn.lock();
        let tx = conn.unchecked_transaction()?;
        Self::write_identity_rows(&tx, identity)?;
        tx.commit()?;
        Ok(())
    }

    pub fn invalidate_embeddings_for_identity_change(
        &self,
        new_identity: &zeroclaw_api::embedding::EmbeddingIdentity,
    ) -> anyhow::Result<usize> {
        let conn = self.conn.lock();
        let tx = conn.unchecked_transaction()?;
        let invalidated = tx.execute(
            "UPDATE memories SET embedding = NULL WHERE embedding IS NOT NULL",
            [],
        )?;
        tx.execute("DELETE FROM embedding_cache", [])?;
        Self::write_identity_rows(&tx, new_identity)?;
        tx.commit()?;
        Ok(invalidated)
    }

    fn write_identity_rows(
        conn: &Connection,
        identity: &zeroclaw_api::embedding::EmbeddingIdentity,
    ) -> anyhow::Result<()> {
        let mut stmt =
            conn.prepare("INSERT OR REPLACE INTO memory_meta (key, value) VALUES (?1, ?2)")?;
        stmt.execute(params!["embedding_provider", identity.provider])?;
        stmt.execute(params!["embedding_model", identity.model])?;
        stmt.execute(params![
            "embedding_dimensions",
            identity.dimensions.to_string()
        ])?;
        Ok(())
    }

    /// Get embedding from cache, or compute + cache it
    pub async fn get_or_compute_embedding(&self, text: &str) -> anyhow::Result<Option<Vec<f32>>> {
        // Snapshot the embedder once so a concurrent `refresh_embedder` swap
        // can't split this call across two providers; the guard is dropped
        // immediately, never held across the `.await` below.
        let embedder = self.embedder.read().clone();
        if embedder.dimensions() == 0 {
            return Ok(None); // Noop embedder
        }

        let hash = Self::content_hash(text);
        let now = Local::now().to_rfc3339();

        // Check cache (offloaded to blocking thread)
        let conn = self.conn.clone();
        let hash_c = hash.clone();
        let now_c = now.clone();
        let cached = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<Vec<f32>>> {
            let conn = conn.lock();
            let mut stmt =
                conn.prepare("SELECT embedding FROM embedding_cache WHERE content_hash = ?1")?;
            let blob: Option<Vec<u8>> = stmt.query_row(params![hash_c], |row| row.get(0)).ok();
            if let Some(bytes) = blob {
                conn.execute(
                    "UPDATE embedding_cache SET accessed_at = ?1 WHERE content_hash = ?2",
                    params![now_c, hash_c],
                )?;
                return Ok(Some(vector::bytes_to_vec(&bytes)));
            }
            Ok(None)
        })
        .await??;

        if cached.is_some() {
            return Ok(cached);
        }

        // Compute embedding (async I/O)
        let embedding = embedder.embed_one(text).await?;
        let bytes = vector::vec_to_bytes(&embedding);

        // Store in cache + LRU eviction (offloaded to blocking thread)
        let current = self.embedder.clone();
        let conn = self.conn.clone();
        let cache_max = self.cache_max as i64;
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let conn = conn.lock();
            // Serialize with swap_embedder. A late result still belongs to its
            // caller, but must never populate the new provider's cache.
            if !Arc::ptr_eq(&current.read(), &embedder) {
                return Ok(());
            }
            conn.execute(
                "INSERT OR REPLACE INTO embedding_cache (content_hash, embedding, created_at, accessed_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![hash, bytes, now, now],
            )?;
            conn.execute(
                "DELETE FROM embedding_cache WHERE content_hash IN (
                    SELECT content_hash FROM embedding_cache
                    ORDER BY accessed_at ASC
                    LIMIT MAX(0, (SELECT COUNT(*) FROM embedding_cache) - ?1)
                )",
                params![cache_max],
            )?;
            Ok(())
        })
        .await??;

        Ok(Some(embedding))
    }

    /// FTS5 BM25 keyword search
    pub fn fts5_search(
        conn: &Connection,
        query: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<(String, f32)>> {
        Self::fts5_search_scoped(conn, query, limit, None, None, None)
    }

    fn fts5_search_scoped(
        conn: &Connection,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        allowed_agent_ids: Option<&[String]>,
        allowed_namespaces: Option<&[String]>,
    ) -> anyhow::Result<Vec<(String, f32)>> {
        // Escape FTS5 special chars and build a bounded MATCH expression.
        let fts_query = Self::build_fts5_match_query(query);

        if fts_query.is_empty() {
            return Ok(Vec::new());
        }

        let mut sql = "SELECT m.id, bm25(memories_fts) as score
                       FROM memories_fts f
                       JOIN memories m ON m.rowid = f.rowid
                       WHERE memories_fts MATCH ?1"
            .to_string();
        let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(fts_query)];
        let mut param_idx = 2;

        if let Some(sid) = session_id {
            let category_placeholders = Self::DURABLE_GLOBAL_CATEGORIES
                .iter()
                .enumerate()
                .map(|(offset, _)| format!("?{}", param_idx + 1 + offset))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = write!(
                sql,
                " AND (m.session_id = ?{param_idx} OR \
                 (m.session_id IS NULL AND m.category IN ({category_placeholders})))"
            );
            param_values.push(Box::new(sid.to_string()));
            for category in &Self::DURABLE_GLOBAL_CATEGORIES {
                param_values.push(Box::new(Self::category_to_str(category)));
            }
            param_idx += 1 + Self::DURABLE_GLOBAL_CATEGORIES.len();
        }
        if let Some(allowed_agent_ids) = allowed_agent_ids
            && !allowed_agent_ids.is_empty()
        {
            let agent_placeholders = (0..allowed_agent_ids.len())
                .map(|offset| format!("?{}", param_idx + offset))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = write!(sql, " AND m.agent_id IN ({agent_placeholders})");
            for agent_id in allowed_agent_ids {
                param_values.push(Box::new(agent_id.clone()));
            }
            param_idx += allowed_agent_ids.len();
        }
        if let Some(allowed_namespaces) = allowed_namespaces
            && !allowed_namespaces.is_empty()
        {
            let namespace_placeholders = (0..allowed_namespaces.len())
                .map(|offset| format!("?{}", param_idx + offset))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = write!(sql, " AND m.namespace IN ({namespace_placeholders})");
            for namespace in allowed_namespaces {
                param_values.push(Box::new(namespace.clone()));
            }
            param_idx += allowed_namespaces.len();
        }

        let _ = write!(sql, " ORDER BY score LIMIT ?{param_idx}");
        param_values.push(Box::new(i64::try_from(limit).unwrap_or(i64::MAX)));
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            param_values.iter().map(AsRef::as_ref).collect();

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_ref.as_slice(), |row| {
            let id: String = row.get(0)?;
            let score: f64 = row.get(1)?;
            // BM25 returns negative scores (lower = better), negate for ranking
            Ok((id, (-score) as f32))
        })?;

        let mut results = Vec::new();
        for row in rows {
            results.push(row?);
        }
        Ok(results)
    }

    /// Build a bounded FTS5 MATCH expression from a raw recall query:
    /// ASCII case-insensitive token dedup preserves the first spelling, and
    /// the OR chain stops at [`MAX_FTS5_QUERY_TERMS`] distinct terms. Each term
    /// goes through [`Self::fts5_term_query`] so syntax quoting stays intact.
    fn build_fts5_match_query(query: &str) -> String {
        let mut seen = std::collections::HashSet::new();
        let mut terms = Vec::new();
        for term in query.split_whitespace() {
            if !seen.insert(term.to_ascii_lowercase()) {
                continue;
            }
            terms.push(Self::fts5_term_query(term));
            if terms.len() >= MAX_FTS5_QUERY_TERMS {
                break;
            }
        }
        terms.join(" OR ")
    }

    fn fts5_term_query(term: &str) -> String {
        if let Some(prefix) = term.strip_suffix('*')
            && !prefix.is_empty()
        {
            let escaped = prefix.replace('"', "\"\"");
            format!("\"{escaped}\"*")
        } else {
            let escaped = term.replace('"', "\"\"");
            format!("\"{escaped}\"")
        }
    }

    fn like_search_pattern(term: &str) -> String {
        if let Some(prefix) = term.strip_suffix('*')
            && !prefix.is_empty()
        {
            return format!("%{}%", Self::escape_like_pattern(prefix));
        }
        format!("%{}%", Self::escape_like_pattern(term))
    }

    fn is_prefix_wildcard_term(term: &str) -> bool {
        matches!(term.strip_suffix('*'), Some(prefix) if !prefix.is_empty())
    }

    fn escape_like_pattern(term: &str) -> String {
        let mut escaped = String::with_capacity(term.len());
        for ch in term.chars() {
            if matches!(ch, '%' | '_' | '\\') {
                escaped.push('\\');
            }
            escaped.push(ch);
        }
        escaped
    }

    fn like_fallback_matches(text: &str, term: &str) -> bool {
        let text = text.to_lowercase();
        if let Some(prefix) = term.strip_suffix('*')
            && !prefix.is_empty()
        {
            let prefix = prefix.to_lowercase();
            return text
                .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
                .any(|token| token.starts_with(&prefix));
        }
        text.contains(&term.to_lowercase())
    }

    /// Vector similarity search: scan embeddings and compute cosine similarity.
    /// Optional `category` and `session_id` filters reduce full-table scans
    /// when the caller already knows the scope of relevant memories.
    ///
    /// A `session_id` filter still admits durable global rows (see
    /// `Self::is_durable_global_row`): global `core`/`daily` facts must be
    /// semantically recallable from sessions that did not write them, while
    /// session-bound rows from other sessions stay excluded.
    pub fn vector_search(
        conn: &Connection,
        query_embedding: &[f32],
        limit: usize,
        category: Option<&str>,
        session_id: Option<&str>,
    ) -> anyhow::Result<Vec<(String, f32)>> {
        Self::vector_search_scoped(
            conn,
            query_embedding,
            limit,
            category,
            session_id,
            None,
            None,
        )
    }

    fn vector_search_scoped(
        conn: &Connection,
        query_embedding: &[f32],
        limit: usize,
        category: Option<&str>,
        session_id: Option<&str>,
        allowed_agent_ids: Option<&[String]>,
        allowed_namespaces: Option<&[String]>,
    ) -> anyhow::Result<Vec<(String, f32)>> {
        let mut sql = "SELECT id, embedding FROM memories WHERE embedding IS NOT NULL".to_string();
        let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        let mut idx = 1;

        if let Some(cat) = category {
            let _ = write!(sql, " AND category = ?{idx}");
            param_values.push(Box::new(cat.to_string()));
            idx += 1;
        }
        if let Some(sid) = session_id {
            let category_placeholders = Self::DURABLE_GLOBAL_CATEGORIES
                .iter()
                .enumerate()
                .map(|(offset, _)| format!("?{}", idx + 1 + offset))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = write!(
                sql,
                " AND (session_id = ?{idx} OR (session_id IS NULL AND category IN ({category_placeholders})))"
            );
            param_values.push(Box::new(sid.to_string()));
            for category in &Self::DURABLE_GLOBAL_CATEGORIES {
                param_values.push(Box::new(Self::category_to_str(category)));
            }
            idx += 1 + Self::DURABLE_GLOBAL_CATEGORIES.len();
        }
        if let Some(allowed_agent_ids) = allowed_agent_ids
            && !allowed_agent_ids.is_empty()
        {
            let agent_placeholders = (0..allowed_agent_ids.len())
                .map(|offset| format!("?{}", idx + offset))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = write!(sql, " AND agent_id IN ({agent_placeholders})");
            for agent_id in allowed_agent_ids {
                param_values.push(Box::new(agent_id.clone()));
            }
            idx += allowed_agent_ids.len();
        }
        if let Some(allowed_namespaces) = allowed_namespaces
            && !allowed_namespaces.is_empty()
        {
            let namespace_placeholders = (0..allowed_namespaces.len())
                .map(|offset| format!("?{}", idx + offset))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = write!(sql, " AND namespace IN ({namespace_placeholders})");
            for namespace in allowed_namespaces {
                param_values.push(Box::new(namespace.clone()));
            }
        }

        let mut stmt = conn.prepare(&sql)?;
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            param_values.iter().map(AsRef::as_ref).collect();
        let rows = stmt.query_map(params_ref.as_slice(), |row| {
            let id: String = row.get(0)?;
            let blob: Vec<u8> = row.get(1)?;
            Ok((id, blob))
        })?;

        let mut scored: Vec<(String, f32)> = Vec::new();
        for row in rows {
            let (id, blob) = row?;
            let emb = vector::bytes_to_vec(&blob);
            let sim = vector::cosine_similarity(query_embedding, &emb);
            if sim > 0.0 {
                scored.push((id, sim));
            }
        }

        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        scored.truncate(limit);
        Ok(scored)
    }

    /// List memories by time range (used when query is empty).
    async fn recall_by_time_only(
        &self,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
        namespaces: Option<NamespaceScope>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let conn = self.conn.clone();
        let sid = session_id.map(String::from);
        let since_owned = since.map(String::from);
        let until_owned = until.map(String::from);

        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<MemoryEntry>> {
            let mut locked = conn.lock();
            let conn = locked.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
            // Pin a real SQLite read snapshot before policy admission, including
            // waits caused by another connection's database lock.
            conn.query_row("SELECT COUNT(*) FROM sqlite_schema", [], |row| row.get::<_, i64>(0))?;
            with_namespaces(namespaces.as_ref(), &mut |namespaces| {
            let since_ref = since_owned.as_deref();
            let until_ref = until_owned.as_deref();

            let mut sql =
                "SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, m.namespace, m.importance, m.superseded_by, m.kind, m.pinned, a.alias, m.agent_id, m.tenant_id \
                 FROM memories m LEFT JOIN agents a ON a.id = m.agent_id \
                 WHERE m.superseded_by IS NULL AND m.principal_id IS NULL AND 1=1"
                    .to_string();
            let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
            let mut idx = 1;

            if let Some(sid) = sid.as_deref() {
                let _ = write!(sql, " AND m.session_id = ?{idx}");
                param_values.push(Box::new(sid.to_string()));
                idx += 1;
            }
            if let Some(s) = since_ref {
                sql.push_str(&Self::created_at_bound_sql(">=", idx));
                param_values.push(Box::new(s.to_string()));
                idx += 1;
            }
            if let Some(u) = until_ref {
                sql.push_str(&Self::created_at_bound_sql("<=", idx));
                param_values.push(Box::new(u.to_string()));
                idx += 1;
            }
            if let Some(namespaces) = namespaces
                && !namespaces.is_empty()
            {
                let namespace_placeholders = (0..namespaces.len())
                    .map(|offset| format!("?{}", idx + offset))
                    .collect::<Vec<_>>()
                    .join(", ");
                let _ = write!(
                    sql,
                    " AND m.namespace IN ({namespace_placeholders})"
                );
                for namespace in namespaces {
                    param_values.push(Box::new(namespace.clone()));
                }
                idx += namespaces.len();
            }
            let _ = write!(sql, " ORDER BY m.updated_at DESC LIMIT ?{idx}");
            param_values.push(Box::new(i64::try_from(limit).unwrap_or(i64::MAX)));

            let mut stmt = conn.prepare(&sql)?;
            let params_ref: Vec<&dyn rusqlite::types::ToSql> =
                param_values.iter().map(AsRef::as_ref).collect();
            let rows = stmt.query_map(params_ref.as_slice(), |row| {
                Ok(MemoryEntry {
                    principal_id: None,
                    id: row.get(0)?,
                    key: row.get(1)?,
                    content: row.get(2)?,
                    category: Self::str_to_category(&row.get::<_, String>(3)?),
                    timestamp: row.get(4)?,
                    session_id: row.get(5)?,
                    score: None,
                    namespace: row.get::<_, Option<String>>(6)?.unwrap_or_else(|| "default".into()),
                    importance: row.get(7)?,
                    superseded_by: row.get(8)?,
                    kind: Self::decode_kind(row.get(9)?),
                    pinned: row.get::<_, i64>(10)? != 0,
                    tenant_id: row.get(13)?,
                    agent_alias: row.get(11)?,
                    agent_id: row.get(12)?,
                })
            })?;

            let mut results = Vec::new();
            for row in rows {
                results.push(row?);
            }
            Ok(results)
            })
        })
        .await?
    }

    async fn recall_scoped(
        &self,
        query: &str,
        limit: usize,
        options: RecallOptions<'_>,
        allowed_namespaces: Option<NamespaceScope>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let RecallOptions {
            session_id,
            since,
            until,
            search_mode,
            allowed_agent_ids,
        } = options;
        let allowed_agent_ids = allowed_agent_ids.unwrap_or_default();
        // Time-only query: list by time range when no keywords.
        // Treat only a bare "*" as the same recent-entry request; keep
        // real wildcard searches such as "wild*" on the keyword path.
        if is_recent_recall_query(query) {
            let recall_limit = if allowed_agent_ids.is_empty() {
                limit
            } else {
                self.count().await?.max(limit)
            };
            let raw = self
                .recall_by_time_only(recall_limit, session_id, since, until, allowed_namespaces)
                .await?;
            if allowed_agent_ids.is_empty() {
                return Ok(raw);
            }
            return Ok(raw
                .into_iter()
                .filter(|entry| {
                    entry
                        .agent_id
                        .as_deref()
                        .is_some_and(|agent_id| allowed_agent_ids.contains(&agent_id))
                })
                .take(limit)
                .collect());
        }

        // Compute query embedding only when needed (skip for BM25-only mode).
        // In hybrid mode a failing embedder costs the vector stage, not the
        // keyword results: recall carries on as BM25-only, the same path a
        // deployment without an embedder takes.
        let embedding_text =
            super::embeddings::query_embedding_text(self.query_prefix.as_deref(), query);
        let search_mode = search_mode.unwrap_or(self.search_mode);
        let query_embedding = match search_mode {
            SearchMode::Bm25 => None,
            SearchMode::Embedding => self.get_or_compute_embedding(&embedding_text).await?,
            SearchMode::Hybrid => match self.get_or_compute_embedding(&embedding_text).await {
                Ok(embedding) => embedding,
                Err(e) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({
                                "error": format!("{e}"),
                            })),
                        "memory recall: query embedding failed; using keyword results only"
                    );
                    None
                }
            },
        };

        let conn = self.conn.clone();
        let query = query.to_string();
        let sid = session_id.map(String::from);
        let since_owned = since.map(String::from);
        let until_owned = until.map(String::from);
        let vector_weight = self.vector_weight;
        let keyword_weight = self.keyword_weight;
        let keyword_global_reach = self.keyword_global_reach;
        let allowed: Vec<String> = allowed_agent_ids
            .iter()
            .map(|id| (*id).to_owned())
            .collect();

        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<MemoryEntry>> {
            let mut locked = conn.lock();
            let conn = locked.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
            // Pin a real SQLite read snapshot before policy admission, including
            // waits caused by another connection's database lock.
            conn.query_row("SELECT COUNT(*) FROM sqlite_schema", [], |row| row.get::<_, i64>(0))?;
            with_namespaces(allowed_namespaces.as_ref(), &mut |namespace_filter| {
            let session_ref = sid.as_deref();
            let since_ref = since_owned.as_deref();
            let until_ref = until_owned.as_deref();
            let agent_filter = if allowed.is_empty() {
                None
            } else {
                Some(allowed.as_slice())
            };
            // The vector stage is live only when an embedder produced a query
            // vector. Durable global rows reach a session-scoped recall when
            // it is live, or on the BM25-only path (stock
            // `embedding_provider = "none"` => Noop embedder, and explicit
            // `search_mode = "bm25"`) when keyword reach is enabled; otherwise
            // the BM25-only path keeps its strict session filter.
            let vector_live = query_embedding.is_some();
            let global_reach = vector_live || keyword_global_reach;
            // Runtime profiles use usize::MAX for unlimited recall.
            let candidate_limit = limit.saturating_mul(2);

            // FTS5 BM25 keyword search (skip for embedding-only mode)
            let keyword_results = if search_mode == SearchMode::Embedding {
                Vec::new()
            } else if namespace_filter.is_some() {
                Self::fts5_search_scoped(
                    &conn,
                    &query,
                    limit * 2,
                    vector_live.then_some(session_ref).flatten(),
                    agent_filter,
                    namespace_filter,
                )
                .unwrap_or_default()
            } else if let Some(agent_filter) = agent_filter {
                if global_reach {
                    Self::fts5_search_scoped(
                        &conn,
                        &query,
                        candidate_limit,
                        session_ref,
                        Some(agent_filter),
                        None,
                    )
                    .unwrap_or_default()
                } else {
                    Self::fts5_search_scoped(
                        &conn,
                        &query,
                        candidate_limit,
                        None,
                        Some(agent_filter),
                        None,
                    )
                    .unwrap_or_default()
                }
            } else if global_reach {
                Self::fts5_search_scoped(&conn, &query, candidate_limit, session_ref, None, None)
                    .unwrap_or_default()
            } else {
                Self::fts5_search(&conn, &query, candidate_limit).unwrap_or_default()
            };

            // Vector similarity search (skip for BM25-only mode)
            let vector_results = if search_mode == SearchMode::Bm25 {
                Vec::new()
            } else if let Some(ref qe) = query_embedding {
                if namespace_filter.is_some() {
                    Self::vector_search_scoped(
                        &conn,
                        qe,
                        limit * 2,
                        None,
                        session_ref,
                        agent_filter,
                        namespace_filter,
                    )
                    .unwrap_or_default()
                } else if let Some(agent_filter) = agent_filter {
                    Self::vector_search_scoped(
                        &conn,
                        qe,
                        candidate_limit,
                        None,
                        session_ref,
                        Some(agent_filter),
                        None,
                    )
                    .unwrap_or_default()
                } else {
                    Self::vector_search(&conn, qe, candidate_limit, None, session_ref)
                        .unwrap_or_default()
                }
            } else {
                Vec::new()
            };

            // Merge results based on search mode
            let merged = if vector_results.is_empty() {
                // FTS-only survivors: map raw BM25 onto the [0, 1] axis
                // (matching hybrid_merge's internal keyword normalization) so
                // downstream relevance thresholding and the injection rerank
                // stage see one calibrated scale, whether or not the vector
                // stage is live. Batch-max normalization; the strict session
                // filter still applies below.
                crate::normalize::bm25_to_unit(&keyword_results)
                    .into_iter()
                    .map(|(id, score)| vector::ScoredResult {
                        id,
                        vector_score: None,
                        keyword_score: Some(score),
                        final_score: score,
                    })
                    .collect::<Vec<_>>()
            } else if keyword_results.is_empty() {
                vector_results
                    .iter()
                    .map(|(id, score)| vector::ScoredResult {
                        id: id.clone(),
                        vector_score: Some(*score),
                        keyword_score: None,
                        final_score: *score,
                    })
                    .collect::<Vec<_>>()
            } else {
                vector::hybrid_merge(
                    &vector_results,
                    &keyword_results,
                    vector_weight,
                    keyword_weight,
                    limit,
                )
            };

            // Fetch full entries for merged results in a single query
            // instead of N round-trips (N+1 pattern).
            let mut results = Vec::new();
            if !merged.is_empty() {
                // Bind one JSON array so large result sets fit SQLite's parameter limit.
                let ids: Vec<_> = merged.iter().map(|scored| scored.id.as_str()).collect();
                let ids_json = serde_json::to_string(&ids)?;
                let mut stmt = conn.prepare(
                    "SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, m.namespace, m.importance, m.superseded_by, m.kind, m.pinned, a.alias, m.agent_id, m.tenant_id \
                     FROM memories m LEFT JOIN agents a ON a.id = m.agent_id \
                     WHERE m.superseded_by IS NULL AND m.principal_id IS NULL \
                       AND m.id IN (SELECT value FROM json_each(?1))"
                )?;
                let rows = stmt.query_map([ids_json], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, Option<f64>>(7)?,
                        row.get::<_, Option<String>>(8)?,
                        row.get::<_, Option<String>>(9)?,
                        row.get::<_, i64>(10)? != 0,
                        row.get::<_, Option<String>>(11)?,
                        row.get::<_, Option<String>>(12)?,
                        row.get::<_, Option<String>>(13)?,
                    ))
                })?;

                let mut entry_map = std::collections::HashMap::new();
                for row in rows {
                    let (
                        id,
                        key,
                        content,
                        cat,
                        ts,
                        sid,
                        ns,
                        imp,
                        sup,
                        kind,
                        pinned,
                        alias,
                        aid,
                        tenant,
                    ) = row?;
                    entry_map.insert(
                        id,
                        (
                            key, content, cat, ts, sid, ns, imp, sup, kind, pinned, alias, aid,
                            tenant,
                        ),
                    );
                }

                for scored in &merged {
                    if let Some((
                        key,
                        content,
                        cat,
                        ts,
                        sid,
                        ns,
                        imp,
                        sup,
                        kind,
                        pinned,
                        alias,
                        aid,
                        tenant,
                    )) = entry_map.remove(&scored.id)
                    {
                        if !crate::timestamp_in_range(&ts, since_ref, until_ref) {
                            continue;
                        }
                        let entry = MemoryEntry {
                            principal_id: None,
                            id: scored.id.clone(),
                            key,
                            content,
                            category: Self::str_to_category(&cat),
                            timestamp: ts,
                            session_id: sid,
                            score: Some(f64::from(scored.final_score)),
                            namespace: ns.unwrap_or_else(|| "default".into()),
                            importance: imp,
                            superseded_by: sup,
                            kind: Self::decode_kind(kind),
                            pinned,
                            tenant_id: tenant,
                            agent_alias: alias,
                            agent_id: aid,
                        };
                        // Session filter for the hybrid stage. With a live
                        // vector stage or keyword reach, durable global rows
                        // are exempt so they reach recall from any session,
                        // whichever stage surfaced them; otherwise the
                        // BM25-only path keeps the strict legacy filter.
                        if let Some(filter_sid) = session_ref
                            && entry.session_id.as_deref() != Some(filter_sid)
                            && !(global_reach
                                && Self::is_durable_global_row(
                                    &entry.category,
                                    entry.session_id.as_deref(),
                                ))
                        {
                            continue;
                        }
                        results.push(entry);
                    }
                }
            }

            // If hybrid returned nothing, fall back to LIKE search.
            if results.is_empty() {
                const MAX_LIKE_KEYWORDS: usize = 8;
                let raw_keywords: Vec<String> = query
                    .split_whitespace()
                    .take(MAX_LIKE_KEYWORDS)
                    .map(str::to_string)
                    .collect();
                if !raw_keywords.is_empty() {
                    let needs_prefix_filter = raw_keywords
                        .iter()
                        .any(|keyword| Self::is_prefix_wildcard_term(keyword));
                    let sql_limit = if needs_prefix_filter {
                        limit.saturating_mul(8).min(limit.saturating_add(512))
                    } else {
                        limit
                    };
                    let patterns: Vec<String> = raw_keywords
                        .iter()
                        .map(|keyword| Self::like_search_pattern(keyword))
                        .collect();
                    let conditions: Vec<String> = patterns
                        .iter()
                        .enumerate()
                        .map(|(i, _)| {
                            format!(
                                "(m.content LIKE ?{} ESCAPE '\\' OR m.key LIKE ?{} ESCAPE '\\')",
                                i * 2 + 1,
                                i * 2 + 2
                            )
                        })
                        .collect();
                    let where_clause = conditions.join(" OR ");
                    let mut param_idx = patterns.len() * 2 + 1;
                    let mut time_conditions = String::new();
                    if since_ref.is_some() {
                        time_conditions.push_str(&Self::created_at_bound_sql(">=", param_idx));
                        param_idx += 1;
                    }
                    if until_ref.is_some() {
                        time_conditions.push_str(&Self::created_at_bound_sql("<=", param_idx));
                        param_idx += 1;
                    }
                    let mut agent_conditions = String::new();
                    if let Some(agent_filter) = agent_filter {
                        let agent_placeholders = (0..agent_filter.len())
                            .map(|offset| format!("?{}", param_idx + offset))
                            .collect::<Vec<_>>()
                            .join(", ");
                        let _ = write!(agent_conditions, " AND m.agent_id IN ({agent_placeholders})");
                        param_idx += agent_filter.len();
                    }
                    let mut namespace_conditions = String::new();
                    if let Some(namespace_filter) = namespace_filter {
                        let namespace_placeholders = (0..namespace_filter.len())
                            .map(|offset| format!("?{}", param_idx + offset))
                            .collect::<Vec<_>>()
                            .join(", ");
                        let _ = write!(
                            namespace_conditions,
                            " AND m.namespace IN ({namespace_placeholders})"
                        );
                        param_idx += namespace_filter.len();
                    }
                    let sql = format!(
                        "SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, m.namespace, m.importance, m.superseded_by, m.kind, m.pinned, a.alias, m.agent_id, m.tenant_id
                         FROM memories m LEFT JOIN agents a ON a.id = m.agent_id
                         WHERE m.superseded_by IS NULL AND m.principal_id IS NULL AND ({where_clause}){time_conditions}{agent_conditions}{namespace_conditions}
                         ORDER BY m.updated_at DESC
                         LIMIT ?{param_idx}"
                    );
                    let mut stmt = conn.prepare(&sql)?;
                    let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
                    for kw in &patterns {
                        param_values.push(Box::new(kw.clone()));
                        param_values.push(Box::new(kw.clone()));
                    }
                    if let Some(s) = since_ref {
                        param_values.push(Box::new(s.to_string()));
                    }
                    if let Some(u) = until_ref {
                        param_values.push(Box::new(u.to_string()));
                    }
                    if let Some(agent_filter) = agent_filter {
                        for agent_id in agent_filter {
                            param_values.push(Box::new(agent_id.clone()));
                        }
                    }
                    if let Some(namespace_filter) = namespace_filter {
                        for namespace in namespace_filter {
                            param_values.push(Box::new(namespace.clone()));
                        }
                    }
                    param_values.push(Box::new(i64::try_from(sql_limit).unwrap_or(i64::MAX)));
                    let params_ref: Vec<&dyn rusqlite::types::ToSql> =
                        param_values.iter().map(AsRef::as_ref).collect();
                    let rows = stmt.query_map(params_ref.as_slice(), |row| {
                        Ok(MemoryEntry {
                            principal_id: None,
                            id: row.get(0)?,
                            key: row.get(1)?,
                            content: row.get(2)?,
                            category: Self::str_to_category(&row.get::<_, String>(3)?),
                            timestamp: row.get(4)?,
                            session_id: row.get(5)?,
                            score: Some(1.0),
                            namespace: row.get::<_, Option<String>>(6)?.unwrap_or_else(|| "default".into()),
                            importance: row.get(7)?,
                            superseded_by: row.get(8)?,
                            kind: Self::decode_kind(row.get(9)?),
                            pinned: row.get::<_, i64>(10)? != 0,
                            tenant_id: row.get(13)?,
                            agent_alias: row.get(11)?,
                            agent_id: row.get(12)?,
                        })
                    })?;
                    for row in rows {
                        let entry = row?;
                        if let Some(sid) = session_ref
                            && entry.session_id.as_deref() != Some(sid) {
                                continue;
                            }
                        if needs_prefix_filter
                            && !raw_keywords.iter().any(|keyword| {
                                Self::like_fallback_matches(&entry.key, keyword)
                                    || Self::like_fallback_matches(&entry.content, keyword)
                            })
                        {
                            continue;
                        }
                        results.push(entry);
                        if results.len() >= limit {
                            break;
                        }
                    }
                }
            }

            results.truncate(limit);
            Ok(results)
            })
        })
        .await?
    }

    /// Recall only rows whose namespace is in `allowed_namespaces`.
    ///
    /// The namespace predicate is applied inside every SQLite search path
    /// before ranking and limiting. This is the authorization boundary for
    /// shared sidecar databases such as `discord.db`; callers must derive the
    /// allowlist from trusted runtime/config identity, never request input.
    pub async fn recall_in_namespaces(
        &self,
        allowed_namespaces: &[String],
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        self.recall_scoped(
            query,
            limit,
            RecallOptions::new(session_id, since, until),
            Some(NamespaceScope::Fixed(allowed_namespaces.to_vec())),
        )
        .await
    }

    /// Search under live authority acquired after the blocking worker and DB
    /// mutex wait. Namespace filtering remains inside SQL before ranking/limit.
    pub async fn recall_with_namespace_authority(
        &self,
        authority: Arc<NamespaceAuthority>,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        self.recall_scoped(
            query,
            limit,
            RecallOptions::new(session_id, since, until),
            Some(NamespaceScope::Live(authority)),
        )
        .await
    }

    /// Replace the live embedder in place. Shared by the runtime
    /// `refresh_embedder` hook (after a `config/set` provider-profile change)
    /// and tests that need to inject a fake embedder. Existing `Arc<dyn Memory>`
    /// holders observe the new embedder on their next embed without rebuilding
    /// the handle.
    pub(crate) fn swap_embedder(&self, embedder: Arc<dyn EmbeddingProvider>) {
        // Publish the new provider and invalidate old entries under the same
        // connection lock used by cache reads and writes.
        let conn = self.conn.lock();
        *self.embedder.write() = embedder;
        // `embedding_cache` is keyed by content hash only, so every cached
        // vector belongs to the *previous* provider/model/dimensions. Drop the
        // cache on swap so the next embed goes through the new embedder instead
        // of returning a stale vector. Best-effort - a cache-clear failure must
        // not block the swap.
        if let Err(e) = conn.execute("DELETE FROM embedding_cache", []) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": e.to_string()})),
                "memory embedder refresh: failed to clear stale embedding cache"
            );
        }
    }

    /// Dimensions of the currently-installed embedder (0 = Noop / no vectors).
    /// Cheap read-only diagnostic; lets callers confirm a live embedder refresh
    /// took effect after a `config/set` provider-profile change.
    pub fn embedder_dimensions(&self) -> usize {
        self.embedder.read().dimensions()
    }
}

impl SqliteMemory {
    /// The physical-key prefix of a private-plane row: the owner, namespace
    /// and tenant of its scope. The composite `UNIQUE (agent_id, key)` table
    /// constraint predates the principal dimension, so private rows encode
    /// every non-agent scope dimension in their physical key; that is what
    /// makes a conflict mean "this scope's own row" and nothing else. The
    /// `principal_id`, `namespace` and `tenant_id` COLUMNS remain the
    /// authoritative predicates on every private-plane statement, and
    /// legacy-plane statements filter `principal_id IS NULL`, so the prefix
    /// is storage layout, not an authorization mechanism.
    ///
    /// The encoding is length-prefixed (`<byte-len>:<bytes>` per segment) so
    /// the mapping from (owner, namespace, tenant, key) to physical key is
    /// injective: no choice of colon-bearing owner/namespace/tenant/key can
    /// produce the same string as a different tuple, and an absent tenant
    /// (`None`, encoded as `-`) is distinct from an empty one (`Some("")`,
    /// encoded as `0:`). Without this a colliding physical key would let one
    /// scope's upsert silently move or overwrite another scope's row.
    fn encode_segment(out: &mut String, seg: &str) {
        // Length in bytes, a colon, then the raw bytes. Because the length is
        // an unambiguous prefix, the reader knows exactly where the segment
        // ends regardless of any colons the segment itself contains.
        out.push_str(&seg.len().to_string());
        out.push(':');
        out.push_str(seg);
    }

    fn principal_physical_prefix(scope: &PrincipalScope) -> String {
        // `p|` marks the private plane; each dimension is length-prefixed.
        // Tenant distinguishes absent (`-`) from present (`t` + segment) so
        // `None` and `Some("")` never collide.
        let mut prefix = String::from("p|");
        Self::encode_segment(&mut prefix, &scope.principal_id);
        Self::encode_segment(&mut prefix, Self::scope_namespace(scope));
        match scope.tenant_id.as_deref() {
            None => prefix.push('-'),
            Some(tenant) => {
                prefix.push('t');
                Self::encode_segment(&mut prefix, tenant);
            }
        }
        prefix.push('|');
        prefix
    }

    /// Physical storage key for a private-plane row.
    fn principal_physical_key(scope: &PrincipalScope, key: &str) -> String {
        format!("{}{key}", Self::principal_physical_prefix(scope))
    }

    /// Restore the caller-visible key from a private-plane row.
    fn strip_principal_prefix(scope: &PrincipalScope, physical_key: &str) -> String {
        physical_key
            .strip_prefix(&Self::principal_physical_prefix(scope))
            .unwrap_or(physical_key)
            .to_string()
    }

    /// The reserved prefix of private-plane physical keys. Shared-plane
    /// writes refuse it outright so a shared caller can never name a private
    /// row's physical key.
    const PRIVATE_KEY_PREFIX: &'static str = "p|";

    /// The agent alias a scope resolves to (`None` = the default agent).
    fn scope_agent_alias(scope: &PrincipalScope) -> &str {
        scope.agent_alias.as_deref().unwrap_or("default")
    }

    /// The namespace a scope resolves to (`None` = the default namespace).
    fn scope_namespace(scope: &PrincipalScope) -> &str {
        scope.namespace.as_deref().unwrap_or("default")
    }

    /// SQL predicate binding every scope dimension of a private-plane row:
    /// owner, agent, namespace and tenant, in that parameter order starting
    /// at `first_idx`. `prefix` is the table alias (`"m."`) or `""`. Returns
    /// the fragment (leading ` AND `) and its parameters.
    fn scope_predicate(
        scope: &PrincipalScope,
        prefix: &str,
        first_idx: usize,
    ) -> (String, Vec<Box<dyn rusqlite::types::ToSql>>) {
        let p = first_idx;
        let fragment = format!(
            " AND {prefix}principal_id = ?{p} \
             AND {prefix}agent_id = (SELECT id FROM agents WHERE alias = ?{a} LIMIT 1) \
             AND {prefix}namespace = ?{n} \
             AND {prefix}tenant_id IS ?{t}",
            a = p + 1,
            n = p + 2,
            t = p + 3,
        );
        let params: Vec<Box<dyn rusqlite::types::ToSql>> = vec![
            Box::new(scope.principal_id.clone()),
            Box::new(Self::scope_agent_alias(scope).to_string()),
            Box::new(Self::scope_namespace(scope).to_string()),
            Box::new(scope.tenant_id.clone()),
        ];
        (fragment, params)
    }

    /// The private-plane SELECT column list shared by every private read.
    const PRIVATE_COLUMNS: &'static str = "m.id, m.key, m.content, m.category, m.created_at, m.session_id, \
         m.namespace, m.importance, m.superseded_by, m.kind, m.pinned, \
         a.alias, m.agent_id, m.tenant_id";

    /// Map one private-plane row: owner set, key as the caller sees it.
    fn private_row(
        row: &rusqlite::Row<'_>,
        scope: &PrincipalScope,
    ) -> rusqlite::Result<MemoryEntry> {
        let physical_key: String = row.get(1)?;
        Ok(MemoryEntry {
            principal_id: Some(scope.principal_id.clone()),
            id: row.get(0)?,
            key: Self::strip_principal_prefix(scope, &physical_key),
            content: row.get(2)?,
            category: Self::str_to_category(&row.get::<_, String>(3)?),
            timestamp: row.get(4)?,
            session_id: row.get(5)?,
            score: None,
            namespace: row
                .get::<_, Option<String>>(6)?
                .unwrap_or_else(|| "default".into()),
            importance: row.get(7)?,
            superseded_by: row.get(8)?,
            kind: Self::decode_kind(row.get(9)?),
            pinned: row.get::<_, i64>(10)? != 0,
            tenant_id: row.get(13)?,
            agent_alias: row.get(11)?,
            agent_id: row.get(12)?,
        })
    }
}

#[async_trait]
impl Memory for SqliteMemory {
    fn name(&self) -> &str {
        "sqlite"
    }

    fn upserts_by_owner_and_key(&self) -> bool {
        true
    }

    fn refresh_embedder(
        &self,
        model_provider: &str,
        api_key: Option<&str>,
        model: &str,
        dimensions: usize,
    ) {
        // Rebuild from the freshly-resolved settings and swap in place. No
        // provider state is duplicated into a separate cache — the endpoint/key
        // come from the canonical config via the runtime resolver.
        let embedder: Arc<dyn EmbeddingProvider> =
            Arc::from(zeroclaw_providers::embedding::create_embedding_provider(
                model_provider,
                api_key,
                model,
                dimensions,
            ));
        self.swap_embedder(embedder);
    }

    async fn store(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
    ) -> anyhow::Result<()> {
        // Trait-level `store` has no agent context; route through
        // `store_with_agent` so the row gets attributed to the default
        // agent (the NOT NULL FK on `agent_id` rejects unattributed
        // inserts).
        self.store_with_agent(key, content, category, session_id, None, None, None)
            .await
    }

    async fn recall(
        &self,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        self.recall_scoped(
            query,
            limit,
            RecallOptions::new(session_id, since, until),
            None,
        )
        .await
    }

    async fn recall_with_options(
        &self,
        query: &str,
        limit: usize,
        options: RecallOptions<'_>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        self.recall_scoped(query, limit, options, None).await
    }

    async fn get(&self, key: &str) -> anyhow::Result<Option<MemoryEntry>> {
        let conn = self.conn.clone();
        let key = key.to_string();

        tokio::task::spawn_blocking(move || -> anyhow::Result<Option<MemoryEntry>> {
            let conn = conn.lock();
            let mut stmt = conn.prepare(
                "SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, m.namespace, m.importance, m.superseded_by, m.kind, m.pinned, a.alias, m.agent_id, m.tenant_id \
                 FROM memories m LEFT JOIN agents a ON a.id = m.agent_id \
                 WHERE m.key = ?1 AND m.principal_id IS NULL",
            )?;

            let mut rows = stmt.query_map(params![key], |row| {
                Ok(MemoryEntry {
                    principal_id: None,
                    id: row.get(0)?,
                    key: row.get(1)?,
                    content: row.get(2)?,
                    category: Self::str_to_category(&row.get::<_, String>(3)?),
                    timestamp: row.get(4)?,
                    session_id: row.get(5)?,
                    score: None,
                    namespace: row.get::<_, Option<String>>(6)?.unwrap_or_else(|| "default".into()),
                    importance: row.get(7)?,
                    superseded_by: row.get(8)?,
                    kind: Self::decode_kind(row.get(9)?),
                    pinned: row.get::<_, i64>(10)? != 0,
                    tenant_id: row.get(13)?,
                    agent_alias: row.get(11)?,
                    agent_id: row.get(12)?,
                })
            })?;

            match rows.next() {
                Some(Ok(entry)) => Ok(Some(entry)),
                _ => Ok(None),
            }
        })
        .await?
    }

    async fn get_for_agent(
        &self,
        key: &str,
        agent_id: &str,
    ) -> anyhow::Result<Option<MemoryEntry>> {
        let conn = self.conn.clone();
        let key = key.to_string();
        let agent_id = agent_id.to_string();

        tokio::task::spawn_blocking(move || -> anyhow::Result<Option<MemoryEntry>> {
            let conn = conn.lock();
            let mut stmt = conn.prepare(
                "SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, m.namespace, m.importance, m.superseded_by, m.kind, m.pinned, a.alias, m.agent_id, m.tenant_id \
                 FROM memories m LEFT JOIN agents a ON a.id = m.agent_id \
                 WHERE m.key = ?1 AND m.agent_id = ?2 AND m.principal_id IS NULL",
            )?;

            let mut rows = stmt.query_map(params![key, agent_id], |row| {
                Ok(MemoryEntry {
                    principal_id: None,
                    id: row.get(0)?,
                    key: row.get(1)?,
                    content: row.get(2)?,
                    category: Self::str_to_category(&row.get::<_, String>(3)?),
                    timestamp: row.get(4)?,
                    session_id: row.get(5)?,
                    score: None,
                    namespace: row.get::<_, Option<String>>(6)?.unwrap_or_else(|| "default".into()),
                    importance: row.get(7)?,
                    superseded_by: row.get(8)?,
                    kind: Self::decode_kind(row.get(9)?),
                    pinned: row.get::<_, i64>(10)? != 0,
                    tenant_id: row.get(13)?,
                    agent_alias: row.get(11)?,
                    agent_id: row.get(12)?,
                })
            })?;

            match rows.next() {
                Some(Ok(entry)) => Ok(Some(entry)),
                _ => Ok(None),
            }
        })
        .await?
    }

    async fn list(
        &self,
        category: Option<&MemoryCategory>,
        session_id: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let conn = self.conn.clone();
        let category = category.map(Self::category_to_str);
        let sid = session_id.map(String::from);

        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<MemoryEntry>> {
            let conn = conn.lock();

            let row_mapper = |row: &rusqlite::Row| -> rusqlite::Result<MemoryEntry> {
                Ok(MemoryEntry {
                    principal_id: None,
                    id: row.get(0)?,
                    key: row.get(1)?,
                    content: row.get(2)?,
                    category: Self::str_to_category(&row.get::<_, String>(3)?),
                    timestamp: row.get(4)?,
                    session_id: row.get(5)?,
                    score: None,
                    namespace: row.get::<_, Option<String>>(6)?.unwrap_or_else(|| "default".into()),
                    importance: row.get(7)?,
                    superseded_by: row.get(8)?,
                    kind: Self::decode_kind(row.get(9)?),
                    pinned: row.get::<_, i64>(10)? != 0,
                    tenant_id: row.get(13)?,
                    agent_alias: row.get(11)?,
                    agent_id: row.get(12)?,
                })
            };

            // List callers page, export or delete from the complete matching set.
            let mut sql = String::from(
                "SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, m.namespace, m.importance, m.superseded_by, m.kind, m.pinned, a.alias, m.agent_id, m.tenant_id
                 FROM memories m LEFT JOIN agents a ON a.id = m.agent_id
                 WHERE m.superseded_by IS NULL AND m.principal_id IS NULL",
            );
            let mut filters = Vec::new();
            if let Some(cat) = category {
                sql.push_str(" AND m.category = ?");
                filters.push(cat);
            }
            if let Some(sid) = sid {
                sql.push_str(" AND m.session_id = ?");
                filters.push(sid);
            }
            sql.push_str(" ORDER BY m.updated_at DESC");

            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(filters), row_mapper)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await?
    }

    async fn forget(&self, key: &str) -> anyhow::Result<bool> {
        let key = key.to_string();
        self.delete_memories(move |tx| {
            tx.execute(
                "DELETE FROM memories WHERE key = ?1 AND principal_id IS NULL",
                params![key],
            )
        })
        .await
        .map(|affected| affected > 0)
    }

    async fn forget_if_provenance(
        &self,
        key: &str,
        namespace: &str,
        session_id: Option<&str>,
        agent_id: Option<&str>,
    ) -> anyhow::Result<bool> {
        let conn = self.conn.clone();
        let key = key.to_string();
        let namespace = namespace.to_string();
        let session_id = session_id.map(str::to_string);
        let agent_id = agent_id.map(str::to_string);

        tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
            let conn = conn.lock();
            let affected = conn.execute(
                "DELETE FROM memories
                 WHERE key = ?1 AND namespace = ?2
                   AND session_id IS ?3 AND agent_id IS ?4",
                params![key, namespace, session_id, agent_id],
            )?;
            Ok(affected > 0)
        })
        .await?
    }

    async fn forget_for_agent(&self, key: &str, agent_id: &str) -> anyhow::Result<bool> {
        let key = key.to_string();
        let agent_id = agent_id.to_string();
        self.delete_memories(move |tx| {
            tx.execute(
                "DELETE FROM memories WHERE key = ?1 AND agent_id = ?2 AND principal_id IS NULL",
                params![key, agent_id],
            )
        })
        .await
        .map(|affected| affected > 0)
    }

    async fn store_for_principal(
        &self,
        scope: &PrincipalScope,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let conn = self.conn.clone();
        let physical_key = Self::principal_physical_key(scope, key);
        let principal = scope.principal_id.clone();
        let agent_alias = Self::scope_agent_alias(scope).to_string();
        let namespace = Self::scope_namespace(scope).to_string();
        let tenant_id = scope.tenant_id.clone();
        let visible_key = key.to_string();
        let content = content.to_string();
        let sid = session_id.map(String::from);

        let policy = PolicyEnforcer::current_store();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let conn = conn.lock();
            let now = Local::now().to_rfc3339();
            let cat = Self::category_to_str(&category);
            let id = Uuid::new_v4().to_string();
            // The scope's agent must exist as a row: a principal permitted
            // only a non-default agent stores under that agent from the
            // first write, the same way the shared plane ensures aliases.
            let agent_id =
                zeroclaw_config::schema::v2::sqlite_ensure_agent_uuid(&conn, &agent_alias)?;
            // Every scope dimension travels in the statement that stores the
            // row (atomic predicate). The physical key is an injective encoding
            // of (owner, namespace, tenant, key), so a conflict on the
            // UNIQUE(agent_id, key) constraint is this exact scope's own row.
            // The UPDATE is nonetheless guarded on the full scope — owner AND
            // namespace AND tenant of the existing row must match the incoming
            // one — so that even a hypothetical key collision can never
            // silently move or overwrite a row that belongs to a different
            // scope dimension: the guard fails the update to zero rows and the
            // write is refused rather than reported as stored. `IS` is used
            // throughout so a NULL tenant compares equal to a NULL tenant.
            let tx = Self::begin_checked_store(
                &conn,
                policy.as_deref(),
                Some(&agent_id),
                &physical_key,
                &visible_key,
                &namespace,
                &cat,
            )?;
            let changed = conn.execute(
                "INSERT INTO memories (
                    id, key, content, category, created_at, updated_at,
                    session_id, namespace, importance, agent_id, tenant_id, principal_id
                 )
                 VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0.5, ?9, ?10, ?11
                 )
                 ON CONFLICT(agent_id, key) DO UPDATE SET
                    content = excluded.content,
                    category = excluded.category,
                    updated_at = excluded.updated_at,
                    session_id = excluded.session_id,
                    namespace = excluded.namespace,
                    tenant_id = excluded.tenant_id
                 WHERE memories.principal_id IS excluded.principal_id
                   AND memories.namespace IS excluded.namespace
                   AND memories.tenant_id IS excluded.tenant_id",
                params![
                    id,
                    physical_key,
                    content,
                    cat,
                    now,
                    now,
                    sid,
                    namespace,
                    agent_id,
                    tenant_id,
                    principal
                ],
            )?;
            if changed == 0 {
                anyhow::bail!(
                    "memory key {visible_key:?} is held by another plane under agent \
                     {agent_alias:?}; the private plane cannot overwrite it"
                );
            }
            if let Some(tx) = tx {
                tx.commit()?;
            }
            Ok(())
        })
        .await?
    }

    async fn recall_for_principal(
        &self,
        scope: &PrincipalScope,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let conn = self.conn.clone();
        let scope = scope.clone();
        let query = query.to_string();
        let sid = session_id.map(String::from);
        let since_owned = since.map(String::from);
        let until_owned = until.map(String::from);

        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<MemoryEntry>> {
            let conn = conn.lock();
            // Keyword/time recall over the private plane only. The
            // embedding/rerank pipeline stays on the shared plane; private
            // rows are operator-curated notes reached over RPC.
            let (scope_sql, mut param_values) = Self::scope_predicate(&scope, "m.", 1);
            let mut sql = format!(
                "SELECT {} FROM memories m LEFT JOIN agents a ON a.id = m.agent_id \
                 WHERE m.superseded_by IS NULL{scope_sql}",
                Self::PRIVATE_COLUMNS
            );
            let mut idx = param_values.len() + 1;
            let trimmed = query.trim();
            if !(trimmed.is_empty() || trimmed == "*") {
                let _ = write!(sql, " AND m.content LIKE ?{idx} ESCAPE '\\'");
                let escaped = trimmed
                    .replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_");
                param_values.push(Box::new(format!("%{escaped}%")));
                idx += 1;
            }
            if let Some(sid) = sid.as_deref() {
                let _ = write!(sql, " AND m.session_id = ?{idx}");
                param_values.push(Box::new(sid.to_string()));
                idx += 1;
            }
            if let Some(since) = since_owned.as_deref() {
                sql.push_str(&Self::created_at_bound_sql(">=", idx));
                param_values.push(Box::new(since.to_string()));
                idx += 1;
            }
            if let Some(until) = until_owned.as_deref() {
                sql.push_str(&Self::created_at_bound_sql("<=", idx));
                param_values.push(Box::new(until.to_string()));
                idx += 1;
            }
            let _ = write!(sql, " ORDER BY m.updated_at DESC LIMIT ?{idx}");
            param_values.push(Box::new(limit as i64));

            let mut stmt = conn.prepare(&sql)?;
            let params_ref: Vec<&dyn rusqlite::types::ToSql> = param_values
                .iter()
                .map(std::convert::AsRef::as_ref)
                .collect();
            let rows =
                stmt.query_map(params_ref.as_slice(), |row| Self::private_row(row, &scope))?;
            let mut results = Vec::new();
            for row in rows {
                results.push(row?);
            }
            Ok(results)
        })
        .await?
    }

    async fn list_for_principal(
        &self,
        scope: &PrincipalScope,
        category: Option<&MemoryCategory>,
        session_id: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let conn = self.conn.clone();
        let scope = scope.clone();
        let category = category.map(Self::category_to_str);
        let sid = session_id.map(String::from);

        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<MemoryEntry>> {
            let conn = conn.lock();
            // The category predicate is applied in SQL, before the limit,
            // and compared on the stored string so `core` and `Core` are the
            // same category whichever spelling the caller used.
            let (scope_sql, mut param_values) = Self::scope_predicate(&scope, "m.", 1);
            let mut sql = format!(
                "SELECT {} FROM memories m LEFT JOIN agents a ON a.id = m.agent_id \
                 WHERE m.superseded_by IS NULL{scope_sql}",
                Self::PRIVATE_COLUMNS
            );
            let mut idx = param_values.len() + 1;
            if let Some(cat) = category {
                let _ = write!(sql, " AND m.category = ?{idx}");
                param_values.push(Box::new(cat));
                idx += 1;
            }
            if let Some(sid) = sid {
                let _ = write!(sql, " AND m.session_id = ?{idx}");
                param_values.push(Box::new(sid));
            }
            sql.push_str(" ORDER BY m.updated_at DESC");
            let mut stmt = conn.prepare(&sql)?;
            let params_ref: Vec<&dyn rusqlite::types::ToSql> = param_values
                .iter()
                .map(std::convert::AsRef::as_ref)
                .collect();
            let rows =
                stmt.query_map(params_ref.as_slice(), |row| Self::private_row(row, &scope))?;
            let mut results = Vec::new();
            for row in rows {
                results.push(row?);
            }
            Ok(results)
        })
        .await?
    }

    async fn get_for_principal(
        &self,
        scope: &PrincipalScope,
        key: &str,
    ) -> anyhow::Result<Option<MemoryEntry>> {
        let conn = self.conn.clone();
        let scope = scope.clone();
        let physical_key = Self::principal_physical_key(&scope, key);

        tokio::task::spawn_blocking(move || -> anyhow::Result<Option<MemoryEntry>> {
            let conn = conn.lock();
            let (scope_sql, mut param_values) = Self::scope_predicate(&scope, "m.", 2);
            let sql = format!(
                "SELECT {} FROM memories m LEFT JOIN agents a ON a.id = m.agent_id \
                 WHERE m.key = ?1{scope_sql}",
                Self::PRIVATE_COLUMNS
            );
            param_values.insert(0, Box::new(physical_key));
            let mut stmt = conn.prepare(&sql)?;
            let params_ref: Vec<&dyn rusqlite::types::ToSql> = param_values
                .iter()
                .map(std::convert::AsRef::as_ref)
                .collect();
            let mut rows =
                stmt.query_map(params_ref.as_slice(), |row| Self::private_row(row, &scope))?;
            // Absence and a decoding failure are different answers.
            match rows.next() {
                Some(Ok(entry)) => Ok(Some(entry)),
                Some(Err(e)) => Err(e.into()),
                None => Ok(None),
            }
        })
        .await?
    }

    async fn forget_for_principal(
        &self,
        scope: &PrincipalScope,
        key: &str,
    ) -> anyhow::Result<bool> {
        let scope = scope.clone();
        let physical_key = Self::principal_physical_key(&scope, key);

        self.delete_memories(move |tx| {
            // Ownership predicate and delete are one statement.
            let (scope_sql, mut param_values) = Self::scope_predicate(&scope, "", 2);
            let sql = format!("DELETE FROM memories WHERE key = ?1{scope_sql}");
            param_values.insert(0, Box::new(physical_key));
            let params_ref: Vec<&dyn rusqlite::types::ToSql> = param_values
                .iter()
                .map(std::convert::AsRef::as_ref)
                .collect();
            tx.execute(&sql, params_ref.as_slice())
        })
        .await
        .map(|affected| affected > 0)
    }

    async fn count_for_principal(&self, scope: &PrincipalScope) -> anyhow::Result<usize> {
        let conn = self.conn.clone();
        let scope = scope.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<usize> {
            let conn = conn.lock();
            let (scope_sql, param_values) = Self::scope_predicate(&scope, "", 1);
            let sql =
                format!("SELECT COUNT(*) FROM memories WHERE superseded_by IS NULL{scope_sql}");
            let params_ref: Vec<&dyn rusqlite::types::ToSql> = param_values
                .iter()
                .map(std::convert::AsRef::as_ref)
                .collect();
            let count: i64 = conn.query_row(&sql, params_ref.as_slice(), |row| row.get(0))?;
            Ok(count as usize)
        })
        .await?
    }

    async fn export_for_principal(
        &self,
        scope: &PrincipalScope,
        filter: &ExportFilter,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let conn = self.conn.clone();
        let scope = scope.clone();
        let filter = filter.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<MemoryEntry>> {
            let conn = conn.lock();
            // The scope already fixes the namespace; the filter's namespace,
            // if any, must agree or nothing matches.
            let (scope_sql, mut param_values) = Self::scope_predicate(&scope, "m.", 1);
            let mut sql = format!(
                "SELECT {} FROM memories m LEFT JOIN agents a ON a.id = m.agent_id \
                 WHERE 1=1{scope_sql}",
                Self::PRIVATE_COLUMNS
            );
            let mut idx = param_values.len() + 1;
            if let Some(ref ns) = filter.namespace {
                let _ = write!(sql, " AND m.namespace = ?{idx}");
                param_values.push(Box::new(ns.clone()));
                idx += 1;
            }
            if let Some(ref sid) = filter.session_id {
                let _ = write!(sql, " AND m.session_id = ?{idx}");
                param_values.push(Box::new(sid.clone()));
                idx += 1;
            }
            if let Some(ref cat) = filter.category {
                let _ = write!(sql, " AND m.category = ?{idx}");
                param_values.push(Box::new(Self::category_to_str(cat)));
                idx += 1;
            }
            if let Some(ref since) = filter.since {
                sql.push_str(&Self::created_at_bound_sql(">=", idx));
                param_values.push(Box::new(since.clone()));
                idx += 1;
            }
            if let Some(ref until) = filter.until {
                sql.push_str(&Self::created_at_bound_sql("<=", idx));
                param_values.push(Box::new(until.clone()));
            }
            sql.push_str(" ORDER BY m.created_at ASC");
            let mut stmt = conn.prepare(&sql)?;
            let params_ref: Vec<&dyn rusqlite::types::ToSql> = param_values
                .iter()
                .map(std::convert::AsRef::as_ref)
                .collect();
            let rows =
                stmt.query_map(params_ref.as_slice(), |row| Self::private_row(row, &scope))?;
            let mut results = Vec::new();
            for row in rows {
                results.push(row?);
            }
            Ok(results)
        })
        .await?
    }

    async fn purge_namespace_for_principal(
        &self,
        scope: &PrincipalScope,
        namespace: &str,
    ) -> anyhow::Result<usize> {
        // The purged namespace is the one named, within the scope's owner,
        // agent and tenant.
        let scope = scope.clone().with_namespace(Some(namespace.to_string()));
        self.delete_memories(move |tx| {
            let (scope_sql, param_values) = Self::scope_predicate(&scope, "", 1);
            let sql = format!("DELETE FROM memories WHERE 1=1{scope_sql}");
            let params_ref: Vec<&dyn rusqlite::types::ToSql> = param_values
                .iter()
                .map(std::convert::AsRef::as_ref)
                .collect();
            tx.execute(&sql, params_ref.as_slice())
        })
        .await
    }

    async fn purge_session_for_principal(
        &self,
        scope: &PrincipalScope,
        session_id: &str,
    ) -> anyhow::Result<usize> {
        let scope = scope.clone();
        let session_id = session_id.to_string();
        self.delete_memories(move |tx| {
            let (scope_sql, mut param_values) = Self::scope_predicate(&scope, "", 2);
            let sql = format!("DELETE FROM memories WHERE session_id = ?1{scope_sql}");
            param_values.insert(0, Box::new(session_id));
            let params_ref: Vec<&dyn rusqlite::types::ToSql> = param_values
                .iter()
                .map(std::convert::AsRef::as_ref)
                .collect();
            tx.execute(&sql, params_ref.as_slice())
        })
        .await
    }

    // The legacy bulk deletes act on the SHARED plane only (`principal_id
    // IS NULL`): a handle without principal context can never reach a
    // private row, whatever session, namespace or agent it names. Private
    // rows are purged through the `*_for_principal` forms, whose DELETE
    // carries the owner.

    async fn purge_namespace(&self, namespace: &str) -> anyhow::Result<usize> {
        let namespace = namespace.to_string();
        self.delete_memories(move |tx| {
            tx.execute(
                "DELETE FROM memories WHERE namespace = ?1 AND principal_id IS NULL",
                params![namespace],
            )
        })
        .await
    }

    async fn purge_session(&self, session_id: &str) -> anyhow::Result<usize> {
        let session_id = session_id.to_string();
        self.delete_memories(move |tx| {
            tx.execute(
                "DELETE FROM memories WHERE session_id = ?1 AND principal_id IS NULL",
                params![session_id],
            )
        })
        .await
    }

    async fn purge_session_for_agent(
        &self,
        session_id: &str,
        agent_id: &str,
    ) -> anyhow::Result<usize> {
        let session_id = session_id.to_string();
        let agent_id = agent_id.to_string();
        self.delete_memories(move |tx| {
            tx.execute(
                "DELETE FROM memories WHERE session_id = ?1 AND agent_id = ?2 \
                 AND principal_id IS NULL",
                params![session_id, agent_id],
            )
        })
        .await
    }

    async fn purge_agent(&self, agent_alias: &str) -> anyhow::Result<usize> {
        let agent_alias = agent_alias.to_string();
        self.delete_memories(move |tx| {
            tx.execute(
                "DELETE FROM memories WHERE agent_id = (SELECT id FROM agents WHERE alias = ?1 LIMIT 1) \
                 AND principal_id IS NULL",
                params![agent_alias],
            )
        })
        .await
    }

    async fn rename_agent(&self, from: &str, to: &str) -> anyhow::Result<usize> {
        let conn = self.conn.clone();
        let from = from.to_string();
        let to = to.to_string();

        tokio::task::spawn_blocking(move || -> anyhow::Result<usize> {
            let conn = conn.lock();
            // Memory rows ride `memories.agent_id` (FK → agents.id, a stable
            // UUID); only the human `alias` column moves, so this is a single
            // agents-row update. An unknown `from` matches nothing → Ok(0).
            //
            // Collision-safety: `agents.alias` is UNIQUE, and deleting an agent
            // purges its memories but leaves the `agents` row behind (an orphan
            // holding the alias). A bare UPDATE onto a previously-used-then-
            // deleted `to` alias would hit the UNIQUE constraint and fail. We
            // hold the connection lock across the whole sequence (single writer),
            // so: refuse if `to` still has memory rows (a genuine conflict we
            // won't silently merge), otherwise drop the orphan `to` row and
            // proceed. (`COUNT(*)` over a NULL subselect when no `to` row exists
            // is 0, so the common no-collision path falls straight through.)
            let to_rows: i64 = conn.query_row(
                "SELECT COUNT(*) FROM memories WHERE agent_id = (SELECT id FROM agents WHERE alias = ?1 LIMIT 1)",
                params![to],
                |row| row.get(0),
            )?;
            if to_rows > 0 {
                anyhow::bail!(
                    "cannot rename agent memory to `{to}`: an existing memory store under that alias has {to_rows} row(s); refusing to merge"
                );
            }
            // Drop any orphan `to` agents row (verified above to own no memories).
            conn.execute("DELETE FROM agents WHERE alias = ?1", params![to])?;
            let affected = conn.execute(
                "UPDATE agents SET alias = ?2 WHERE alias = ?1",
                params![from, to],
            )?;
            Ok(affected)
        })
        .await?
    }

    async fn count_agent(&self, agent_alias: &str) -> anyhow::Result<usize> {
        let conn = self.conn.clone();
        let agent_alias = agent_alias.to_string();

        tokio::task::spawn_blocking(move || -> anyhow::Result<usize> {
            let conn = conn.lock();
            // Mirror `rename_agent`: it moves the `agents` row (alias -> id), not
            // the memory rows, so residue is the presence of that alias row (0 or
            // 1). A memory-row count would miss an agent with an `agents` row but
            // no memories - a real lag `rename_agent` would still re-point.
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM agents WHERE alias = ?1",
                params![agent_alias],
                |row| row.get(0),
            )?;
            Ok(count as usize)
        })
        .await?
    }

    async fn count(&self) -> anyhow::Result<usize> {
        let conn = self.conn.clone();

        tokio::task::spawn_blocking(move || -> anyhow::Result<usize> {
            let conn = conn.lock();
            let count: i64 =
                conn.query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))?;
            Ok(count as usize)
        })
        .await?
    }

    async fn health_check(&self) -> bool {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || conn.lock().execute_batch("SELECT 1").is_ok())
            .await
            .unwrap_or(false)
    }

    async fn reindex(&self) -> anyhow::Result<usize> {
        // Step 1: Rebuild FTS5 (always safe, cheap)
        {
            let conn = self.conn.clone();
            tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                let conn = conn.lock();
                conn.execute_batch("INSERT INTO memories_fts(memories_fts) VALUES('rebuild');")?;
                Ok(())
            })
            .await??;
        }

        // Step 2: Re-embed memories with NULL vectors, if embedder is configured
        if self.embedder.read().dimensions() == 0 {
            return Ok(0);
        }

        let conn = self.conn.clone();
        let entries: Vec<(String, String)> = tokio::task::spawn_blocking(move || {
            let conn = conn.lock();
            let mut stmt =
                conn.prepare("SELECT id, content FROM memories WHERE embedding IS NULL")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            Ok::<_, anyhow::Error>(rows.filter_map(std::result::Result::ok).collect())
        })
        .await??;

        let mut count = 0;
        for (id, content) in entries {
            let embedding = match self.get_or_compute_embedding(&content).await {
                Ok(embedding) => embedding,
                Err(_) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({
                                "error_key": "memory.reindex_embedding_failed",
                                "memory_id": id,
                            })),
                        "memory reindex: embedding failed; leaving row without a vector for retry"
                    );
                    continue;
                }
            };
            if let Some(emb) = embedding {
                let bytes = vector::vec_to_bytes(&emb);
                let conn = self.conn.clone();
                // The row may have been edited or filled while inference was in flight.
                count += tokio::task::spawn_blocking(move || {
                    conn.lock().execute(
                        "UPDATE memories SET embedding = ?1
                         WHERE id = ?2 AND content = ?3 AND embedding IS NULL",
                        params![bytes, id, content],
                    )
                })
                .await??;
            }
        }

        Ok(count)
    }

    async fn export(&self, filter: &ExportFilter) -> anyhow::Result<Vec<MemoryEntry>> {
        let conn = self.conn.clone();
        let filter = filter.clone();

        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<MemoryEntry>> {
            let conn = conn.lock();
            // Ordinary exports are the shared plane's. Private rows leave
            // storage only through `export_for_principal`, owner attached.
            let mut sql =
                "SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, m.namespace, m.importance, m.superseded_by, m.kind, m.pinned, a.alias, m.agent_id, m.tenant_id \
                 FROM memories m LEFT JOIN agents a ON a.id = m.agent_id \
                 WHERE m.principal_id IS NULL"
                    .to_string();
            let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
            let mut idx = 1;

            if let Some(ref ns) = filter.namespace {
                let _ = write!(sql, " AND m.namespace = ?{idx}");
                param_values.push(Box::new(ns.clone()));
                idx += 1;
            }
            if let Some(ref sid) = filter.session_id {
                let _ = write!(sql, " AND m.session_id = ?{idx}");
                param_values.push(Box::new(sid.clone()));
                idx += 1;
            }
            if let Some(ref cat) = filter.category {
                let _ = write!(sql, " AND m.category = ?{idx}");
                param_values.push(Box::new(Self::category_to_str(cat)));
                idx += 1;
            }
            if let Some(ref since) = filter.since {
                sql.push_str(&Self::created_at_bound_sql(">=", idx));
                param_values.push(Box::new(since.clone()));
                idx += 1;
            }
            if let Some(ref until) = filter.until {
                sql.push_str(&Self::created_at_bound_sql("<=", idx));
                param_values.push(Box::new(until.clone()));
                let _ = idx;
            }
            sql.push_str(" ORDER BY m.created_at ASC");

            let mut stmt = conn.prepare(&sql)?;
            let params_ref: Vec<&dyn rusqlite::types::ToSql> =
                param_values.iter().map(AsRef::as_ref).collect();
            let rows = stmt.query_map(params_ref.as_slice(), |row| {
                Ok(MemoryEntry {
                    principal_id: None,
                    id: row.get(0)?,
                    key: row.get(1)?,
                    content: row.get(2)?,
                    category: Self::str_to_category(&row.get::<_, String>(3)?),
                    timestamp: row.get(4)?,
                    session_id: row.get(5)?,
                    score: None,
                    namespace: row.get::<_, Option<String>>(6)?.unwrap_or_else(|| "default".into()),
                    importance: row.get(7)?,
                    superseded_by: row.get(8)?,
                    kind: Self::decode_kind(row.get(9)?),
                    pinned: row.get::<_, i64>(10)? != 0,
                    tenant_id: row.get(13)?,
                    agent_alias: row.get(11)?,
                    agent_id: row.get(12)?,
                })
            })?;

            let mut results = Vec::new();
            for row in rows {
                results.push(row?);
            }
            Ok(results)
        })
        .await?
    }

    async fn export_agent(&self, agent_alias: &str) -> anyhow::Result<Vec<MemoryEntry>> {
        let conn = self.conn.clone();
        let agent_alias = agent_alias.to_string();

        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<MemoryEntry>> {
            let conn = conn.lock();
            let mut stmt = conn.prepare(
                "SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, m.namespace, m.importance, m.superseded_by, m.kind, m.pinned, a.alias, m.agent_id, m.tenant_id \
                 FROM memories m LEFT JOIN agents a ON a.id = m.agent_id \
                 WHERE m.agent_id = (SELECT id FROM agents WHERE alias = ?1 LIMIT 1) \
                 AND m.principal_id IS NULL \
                 ORDER BY m.created_at ASC",
            )?;
            let rows = stmt.query_map(params![agent_alias], |row| {
                Ok(MemoryEntry {
                    principal_id: None,
                    id: row.get(0)?,
                    key: row.get(1)?,
                    content: row.get(2)?,
                    category: Self::str_to_category(&row.get::<_, String>(3)?),
                    timestamp: row.get(4)?,
                    session_id: row.get(5)?,
                    score: None,
                    namespace: row.get::<_, Option<String>>(6)?.unwrap_or_else(|| "default".into()),
                    importance: row.get(7)?,
                    superseded_by: row.get(8)?,
                    kind: Self::decode_kind(row.get(9)?),
                    pinned: row.get::<_, i64>(10)? != 0,
                    tenant_id: row.get(13)?,
                    agent_alias: row.get(11)?,
                    agent_id: row.get(12)?,
                })
            })?;
            let mut results = Vec::new();
            for row in rows {
                results.push(row?);
            }
            Ok(results)
        })
        .await?
    }

    async fn recall_namespaced(
        &self,
        namespace: &str,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let entries = self
            .recall(query, limit * 2, session_id, since, until)
            .await?;
        let filtered: Vec<MemoryEntry> = entries
            .into_iter()
            .filter(|e| e.namespace == namespace)
            .take(limit)
            .collect();
        Ok(filtered)
    }

    async fn store_with_metadata(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        namespace: Option<&str>,
        importance: Option<f64>,
    ) -> anyhow::Result<()> {
        // Same routing rule as `store`: no agent context at the trait
        // boundary, so attribute to the default agent through
        // `store_with_agent`.
        self.store_row_with_metadata(
            key,
            content,
            category,
            session_id,
            StoreOptions {
                namespace: namespace.map(str::to_string),
                importance,
                ..StoreOptions::default()
            },
            None,
        )
        .await
    }

    async fn store_preserving_provenance(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        namespace: &str,
    ) -> anyhow::Result<bool> {
        // Same default-agent attribution as `store_with_metadata`; the
        // conflicting row is therefore the one this write would replace.
        self.upsert_row_with_metadata(
            key,
            content,
            category,
            session_id,
            StoreOptions {
                namespace: Some(namespace.to_string()),
                ..StoreOptions::default()
            },
            None,
            ProvenanceGuard::PreserveExisting,
        )
        .await
    }

    async fn update_content_if_provenance(
        &self,
        key: &str,
        content: &str,
        namespace: &str,
        session_id: Option<&str>,
        agent_id: Option<&str>,
    ) -> anyhow::Result<bool> {
        let embedding_bytes = match self.get_or_compute_embedding(content).await {
            Ok(embedding) => embedding.map(|embedding| vector::vec_to_bytes(&embedding)),
            Err(error) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "key": key,
                            "error": error.to_string(),
                        })),
                    "memory conditional update: embedding failed; persisting content without a vector"
                );
                None
            }
        };
        let conn = self.conn.clone();
        let key = key.to_string();
        let content = content.to_string();
        let namespace = namespace.to_string();
        let session_id = session_id.map(str::to_string);
        let agent_id = agent_id.map(str::to_string);

        tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
            let conn = conn.lock();
            let affected = conn.execute(
                "UPDATE memories
                 SET content = ?1, embedding = ?2, updated_at = ?3
                 WHERE key = ?4 AND namespace = ?5
                   AND session_id IS ?6 AND agent_id IS ?7",
                params![
                    content,
                    embedding_bytes,
                    Local::now().to_rfc3339(),
                    key,
                    namespace,
                    session_id,
                    agent_id,
                ],
            )?;
            Ok(affected > 0)
        })
        .await?
    }

    async fn store_with_options(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        options: StoreOptions,
    ) -> anyhow::Result<()> {
        self.store_row_with_metadata(key, content, category, session_id, options, None)
            .await
    }

    async fn store_with_options_and_agent(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        options: StoreOptions,
        agent_id: Option<&str>,
    ) -> anyhow::Result<()> {
        self.store_row_with_metadata(key, content, category, session_id, options, agent_id)
            .await
    }

    async fn store_with_agent(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        namespace: Option<&str>,
        importance: Option<f64>,
        agent_id: Option<&str>,
    ) -> anyhow::Result<()> {
        self.store_row_with_metadata(
            key,
            content,
            category,
            session_id,
            StoreOptions {
                namespace: namespace.map(str::to_string),
                importance,
                ..StoreOptions::default()
            },
            agent_id,
        )
        .await
    }

    async fn supersede_for_agent(
        &self,
        superseded_ids: &[String],
        replacement: &str,
        agent_id: &str,
    ) -> anyhow::Result<()> {
        if superseded_ids.is_empty() {
            return Ok(());
        }
        let conn = self.conn.clone();
        let ids = superseded_ids.to_vec();
        let replacement = replacement.to_owned();
        let agent_id = agent_id.to_owned();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let mut conn = conn.lock();
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            // query_one also rejects a key which is another owned row's ID.
            let winner: String = tx
                .query_one(
                    "SELECT id FROM memories WHERE agent_id = ?1 AND principal_id IS NULL
                 AND superseded_by IS NULL AND (id = ?2 OR key = ?2)",
                    params![agent_id, replacement],
                    |row| row.get(0),
                )
                .context("expected one active replacement in the agent's shared memory")?;
            for id in ids {
                let changed = tx.execute(
                    "UPDATE memories SET superseded_by = ?1 WHERE id = ?2 AND id != ?1
                     AND agent_id = ?3 AND principal_id IS NULL AND superseded_by IS NULL",
                    params![winner, id, agent_id],
                )?;
                anyhow::ensure!(
                    changed == 1,
                    "expected a distinct active predecessor in the agent's shared memory"
                );
            }
            tx.commit()?;
            Ok(())
        })
        .await?
    }

    async fn supersede(&self, superseded_ids: &[String], new_id: &str) -> anyhow::Result<()> {
        let conn = self.conn.clone();
        let ids = superseded_ids.to_vec();
        let new_id = new_id.to_string();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let conn = conn.lock();
            crate::conflict::mark_superseded(&conn, &ids, &new_id)
        })
        .await?
    }

    async fn count_in_scope(
        &self,
        namespace: Option<&str>,
        category: Option<&MemoryCategory>,
    ) -> anyhow::Result<u64> {
        let conn = self.conn.clone();
        let namespace = namespace.map(str::to_string);
        let category = category.map(Self::category_to_str);
        tokio::task::spawn_blocking(move || -> anyhow::Result<u64> {
            let conn = conn.lock();
            Self::scope_count(&conn, namespace.as_deref(), category.as_deref())
        })
        .await?
    }

    async fn stats(&self) -> anyhow::Result<MemoryStats> {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<MemoryStats> {
            let conn = conn.lock();
            let total_rows = conn.query_row("SELECT COUNT(*) FROM memories", [], |row| {
                row.get::<_, u64>(0)
            })?;
            let superseded_rows = conn.query_row(
                "SELECT COUNT(*) FROM memories WHERE superseded_by IS NOT NULL",
                [],
                |row| row.get::<_, u64>(0),
            )?;
            let pinned_rows = conn.query_row(
                "SELECT COUNT(*) FROM memories WHERE pinned = 1",
                [],
                |row| row.get::<_, u64>(0),
            )?;
            // Match byte budgeting: SQLite length(TEXT) counts characters.
            let bytes = conn.query_row(
                "SELECT COALESCE(SUM(LENGTH(CAST(content AS BLOB))), 0) FROM memories",
                [],
                |row| row.get::<_, u64>(0),
            )?;
            let mut stmt =
                conn.prepare("SELECT category, COUNT(*) FROM memories GROUP BY category")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?))
            })?;
            let by_category = rows.collect::<Result<Vec<_>, _>>()?;
            Ok(MemoryStats {
                total_rows,
                by_category,
                superseded_rows,
                pinned_rows,
                bytes,
            })
        })
        .await?
    }

    async fn recall_for_agents(
        &self,
        allowed_agent_ids: &[&str],
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let options = RecallOptions::new(session_id, since, until).for_agents(allowed_agent_ids);
        self.recall_scoped(query, limit, options, None).await
    }

    async fn ensure_agent_uuid(&self, alias: &str) -> anyhow::Result<String> {
        let conn = self.conn.clone();
        let alias = alias.to_string();
        tokio::task::spawn_blocking(move || -> anyhow::Result<String> {
            let conn = conn.lock();
            zeroclaw_config::schema::v2::sqlite_ensure_agent_uuid(&conn, &alias)
        })
        .await?
    }
}

impl ::zeroclaw_api::attribution::Attributable for SqliteMemory {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Memory(::zeroclaw_api::attribution::MemoryKind::Sqlite)
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn temp_sqlite() -> (TempDir, SqliteMemory) {
        let tmp = TempDir::new().unwrap();
        let mem = SqliteMemory::new("test", tmp.path()).unwrap();
        (tmp, mem)
    }

    #[tokio::test]
    async fn private_plane_is_isolated_per_principal_and_from_legacy() {
        let (_tmp, mem) = temp_sqlite();
        // Shared-plane row and two principals' private rows under one key.
        mem.store("note", "shared", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store_for_principal(
            &PrincipalScope::new("user:alice"),
            "note",
            "alice-private",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();
        mem.store_for_principal(
            &PrincipalScope::new("user:bob"),
            "note",
            "bob-private",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();

        // Each principal reads only their own row, under the caller key.
        let a = mem
            .get_for_principal(&PrincipalScope::new("user:alice"), "note")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(a.content, "alice-private");
        assert_eq!(a.key, "note");
        assert_eq!(a.principal_id.as_deref(), Some("user:alice"));
        let b = mem
            .get_for_principal(&PrincipalScope::new("user:bob"), "note")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(b.content, "bob-private");

        // The legacy plane never sees private rows...
        let shared = mem.get("note").await.unwrap().unwrap();
        assert_eq!(shared.content, "shared");
        let listed = mem.list(None, None).await.unwrap();
        assert!(
            listed.iter().all(|e| e.principal_id.is_none()),
            "legacy list must exclude private rows: {listed:?}"
        );
        let recalled = mem.recall("private", 10, None, None, None).await.unwrap();
        assert!(
            recalled.is_empty(),
            "legacy recall must exclude private rows: {recalled:?}"
        );

        // ...and private recall sees only the caller's plane.
        let alices = mem
            .recall_for_principal(
                &PrincipalScope::new("user:alice"),
                "private",
                10,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(alices.len(), 1);
        assert_eq!(alices[0].content, "alice-private");
        let alices = mem
            .list_for_principal(&PrincipalScope::new("user:alice"), None, None)
            .await
            .unwrap();
        assert_eq!(alices.len(), 1);
    }

    /// The `UNIQUE (agent_id, key)` constraint knows nothing about planes, so
    /// both upsert directions are owner-guarded: a shared write can neither
    /// name a private physical key nor update a private row, and a private
    /// write never converts a shared row that carries its physical key.
    #[tokio::test]
    async fn plane_boundaries_hold_in_both_upsert_directions() {
        let (_tmp, mem) = temp_sqlite();
        let alice = PrincipalScope::new("user:alice");
        mem.store_for_principal(&alice, "note", "alice-private", MemoryCategory::Core, None)
            .await
            .unwrap();

        // Shared plane -> private row: the reserved prefix is refused before
        // any statement runs, so the private row and its owner are untouched.
        // The physical key is the exact injective encoding of alice's `note`.
        let alice_physical = SqliteMemory::principal_physical_key(&alice, "note");
        assert!(
            alice_physical.starts_with("p|"),
            "private keys carry the reserved marker: {alice_physical}"
        );
        let err = mem
            .store(&alice_physical, "hijack", MemoryCategory::Core, None)
            .await
            .expect_err("a shared write cannot name a private physical key");
        assert!(err.to_string().contains("reserved"), "{err}");
        let row = mem
            .get_for_principal(&alice, "note")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.content, "alice-private");
        assert_eq!(row.principal_id.as_deref(), Some("user:alice"));

        // Private plane -> shared row: a shared row that happens to carry the
        // physical key (planted below the prefix check, as a migration or a
        // foreign tool could) is never converted; the write is refused. The
        // planted key is the exact injective encoding of bob's `secret` scope.
        let bob = PrincipalScope::new("user:bob");
        let planted_key = SqliteMemory::principal_physical_key(&bob, "secret");
        {
            let conn = mem.conn.lock();
            conn.execute(
                "INSERT INTO memories (id, key, content, category, created_at, updated_at, \
                 namespace, importance, agent_id) VALUES ('planted', ?1, \
                 'shared-planted', 'core', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', \
                 'default', 0.5, (SELECT id FROM agents WHERE alias = 'default' LIMIT 1))",
                rusqlite::params![planted_key],
            )
            .unwrap();
        }
        let err = mem
            .store_for_principal(&bob, "secret", "bob-private", MemoryCategory::Core, None)
            .await
            .expect_err("a private write cannot convert a shared row");
        assert!(err.to_string().contains("another plane"), "{err}");
        let planted = mem.get(&planted_key).await.unwrap().unwrap();
        assert_eq!(planted.content, "shared-planted");
        assert!(
            planted.principal_id.is_none(),
            "the shared row keeps no owner"
        );
        assert!(
            mem.get_for_principal(&bob, "secret")
                .await
                .unwrap()
                .is_none()
        );
    }

    /// Ordinary exports and every legacy bulk delete act on the shared plane
    /// only; private rows leave storage through `export_for_principal` and
    /// are purged through the owner-carrying forms.
    #[tokio::test]
    async fn private_rows_never_leave_through_shared_export_or_purge() {
        let (_tmp, mem) = temp_sqlite();
        let alice = PrincipalScope::new("user:alice");
        let bob = PrincipalScope::new("user:bob");
        mem.store("shared-note", "shared", MemoryCategory::Core, Some("s1"))
            .await
            .unwrap();
        mem.store_for_principal(
            &alice,
            "note",
            "alice-core",
            MemoryCategory::Core,
            Some("s1"),
        )
        .await
        .unwrap();
        mem.store_for_principal(&bob, "note", "bob-core", MemoryCategory::Core, Some("s1"))
            .await
            .unwrap();

        let exported = mem.export(&ExportFilter::default()).await.unwrap();
        assert!(
            exported.iter().all(|e| e.principal_id.is_none()),
            "ordinary export must not carry private rows: {exported:?}"
        );
        assert_eq!(exported.len(), 1);
        let by_agent = mem.export_agent("default").await.unwrap();
        assert!(by_agent.iter().all(|e| e.principal_id.is_none()));
        let alices = mem
            .export_for_principal(&alice, &ExportFilter::default())
            .await
            .unwrap();
        assert_eq!(alices.len(), 1);
        assert_eq!(alices[0].key, "note");
        assert_eq!(alices[0].principal_id.as_deref(), Some("user:alice"));

        // Legacy bulk deletes touch only the shared row.
        assert_eq!(mem.purge_session("s1").await.unwrap(), 1);
        assert!(mem.get("shared-note").await.unwrap().is_none());
        assert!(
            mem.get_for_principal(&alice, "note")
                .await
                .unwrap()
                .is_some()
        );
        assert!(mem.get_for_principal(&bob, "note").await.unwrap().is_some());
        assert_eq!(mem.purge_namespace("default").await.unwrap(), 0);
        assert_eq!(mem.purge_agent("default").await.unwrap(), 0);
        assert_eq!(mem.count_for_principal(&alice).await.unwrap(), 1);

        // The owner-carrying purge removes exactly that owner's rows.
        assert_eq!(
            mem.purge_session_for_principal(&alice, "s1").await.unwrap(),
            1
        );
        assert!(
            mem.get_for_principal(&alice, "note")
                .await
                .unwrap()
                .is_none()
        );
        assert!(mem.get_for_principal(&bob, "note").await.unwrap().is_some());
    }

    /// The scope composes agent, namespace and tenant with the owner.
    #[tokio::test]
    async fn private_scope_composes_agent_namespace_and_tenant() {
        let (_tmp, mem) = temp_sqlite();
        mem.ensure_agent_uuid("ops").await.unwrap();
        let on_default = PrincipalScope::new("user:alice");
        let on_ops = PrincipalScope::new("user:alice").with_agent(Some("ops".into()));
        let in_ns = PrincipalScope::new("user:alice").with_namespace(Some("project-x".into()));
        let for_tenant = PrincipalScope::new("user:alice").with_tenant(Some("acme".into()));
        for (scope, content) in [
            (&on_default, "default-agent"),
            (&on_ops, "ops-agent"),
            (&in_ns, "project-x"),
            (&for_tenant, "acme"),
        ] {
            mem.store_for_principal(scope, "plan", content, MemoryCategory::Core, None)
                .await
                .unwrap();
        }
        for (scope, content) in [
            (&on_default, "default-agent"),
            (&on_ops, "ops-agent"),
            (&in_ns, "project-x"),
            (&for_tenant, "acme"),
        ] {
            assert_eq!(
                mem.get_for_principal(scope, "plan")
                    .await
                    .unwrap()
                    .map(|e| e.content),
                Some(content.to_string()),
                "each scope reads its own row"
            );
            assert_eq!(mem.count_for_principal(scope).await.unwrap(), 1);
        }
        // Category filtering happens in storage and normalises spellings.
        mem.store_for_principal(&on_default, "diary", "today", MemoryCategory::Daily, None)
            .await
            .unwrap();
        let cores = mem
            .list_for_principal(
                &on_default,
                Some(&MemoryCategory::Custom("core".into())),
                None,
            )
            .await
            .unwrap();
        assert_eq!(cores.len(), 1, "`core` names the Core category: {cores:?}");
        assert_eq!(cores[0].key, "plan");
    }

    #[tokio::test]
    async fn private_forget_is_an_atomic_ownership_predicate() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("note", "shared", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store_for_principal(
            &PrincipalScope::new("user:alice"),
            "note",
            "alice-private",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();

        // Bob cannot delete Alice's row; the shared row is untouchable
        // through the private path and private rows untouchable through
        // the legacy path.
        assert!(
            !mem.forget_for_principal(&PrincipalScope::new("user:bob"), "note")
                .await
                .unwrap()
        );
        assert!(
            mem.get_for_principal(&PrincipalScope::new("user:alice"), "note")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            mem.forget("note").await.unwrap(),
            "legacy forget takes the shared row"
        );
        assert!(
            mem.get_for_principal(&PrincipalScope::new("user:alice"), "note")
                .await
                .unwrap()
                .is_some(),
            "the private row survives a legacy bare-key delete"
        );
        assert!(
            mem.forget_for_principal(&PrincipalScope::new("user:alice"), "note")
                .await
                .unwrap()
        );
        assert!(
            mem.get_for_principal(&PrincipalScope::new("user:alice"), "note")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn private_store_upserts_within_one_principal() {
        let (_tmp, mem) = temp_sqlite();
        mem.store_for_principal(
            &PrincipalScope::new("user:alice"),
            "note",
            "v1",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();
        mem.store_for_principal(
            &PrincipalScope::new("user:alice"),
            "note",
            "v2",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();
        let a = mem
            .get_for_principal(&PrincipalScope::new("user:alice"), "note")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(a.content, "v2", "same-principal same-key store upserts");
        let listed = mem
            .list_for_principal(&PrincipalScope::new("user:alice"), None, None)
            .await
            .unwrap();
        assert_eq!(listed.len(), 1);
    }

    /// The physical key is an injective encoding of the full scope, so inputs
    /// that a naive colon-join would collide are kept as independent rows:
    /// reads, exports and deletes act on exactly one of them. Also asserts an
    /// absent tenant (`None`) is distinct from an empty one (`Some("")`).
    #[tokio::test]
    async fn private_keys_are_unambiguous_across_scope_dimensions() {
        let (_tmp, mem) = temp_sqlite();
        let owner = "user:alice";

        // A naive `p:{owner}:{ns}:{tenant}:{key}` join collides these two:
        //   ns="a", tenant="b",  key="k"      -> p:user:alice:a:b:k
        //   ns="a", tenant="",   key="b:k"    -> p:user:alice:a::b:k  (close)
        //   ns="a:b", tenant="", key="k"      -> p:user:alice:a:b::k
        // The cleanest witness: a colon in the namespace vs. a colon in the
        // key. Under length-prefixed encoding these are provably distinct.
        let scope_a = PrincipalScope::new(owner)
            .with_namespace(Some("a:b".to_string()))
            .with_tenant(None);
        let scope_b = PrincipalScope::new(owner)
            .with_namespace(Some("a".to_string()))
            .with_tenant(None);

        mem.store_for_principal(&scope_a, "k", "content-A", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store_for_principal(&scope_b, "b:k", "content-B", MemoryCategory::Core, None)
            .await
            .unwrap();

        // Distinct physical keys — no silent overwrite.
        assert_ne!(
            SqliteMemory::principal_physical_key(&scope_a, "k"),
            SqliteMemory::principal_physical_key(&scope_b, "b:k"),
            "colon-bearing namespace/key must not collapse to one physical key"
        );

        // Independent reads.
        let a = mem.get_for_principal(&scope_a, "k").await.unwrap().unwrap();
        let b = mem
            .get_for_principal(&scope_b, "b:k")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(a.content, "content-A");
        assert_eq!(b.content, "content-B");

        // Deleting one leaves the other intact.
        mem.forget_for_principal(&scope_a, "k").await.unwrap();
        assert!(
            mem.get_for_principal(&scope_a, "k")
                .await
                .unwrap()
                .is_none()
        );
        let still_b = mem
            .get_for_principal(&scope_b, "b:k")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(still_b.content, "content-B", "the sibling row survives");

        // Absent tenant is distinct from an empty tenant.
        let none_tenant = PrincipalScope::new(owner)
            .with_namespace(Some("n".to_string()))
            .with_tenant(None);
        let empty_tenant = PrincipalScope::new(owner)
            .with_namespace(Some("n".to_string()))
            .with_tenant(Some(String::new()));
        assert_ne!(
            SqliteMemory::principal_physical_key(&none_tenant, "t"),
            SqliteMemory::principal_physical_key(&empty_tenant, "t"),
            "None tenant and Some(\"\") tenant must not collide"
        );
        mem.store_for_principal(&none_tenant, "t", "no-tenant", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store_for_principal(
            &empty_tenant,
            "t",
            "empty-tenant",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            mem.get_for_principal(&none_tenant, "t")
                .await
                .unwrap()
                .unwrap()
                .content,
            "no-tenant"
        );
        assert_eq!(
            mem.get_for_principal(&empty_tenant, "t")
                .await
                .unwrap()
                .unwrap()
                .content,
            "empty-tenant"
        );
    }

    #[tokio::test]
    async fn sqlite_name() {
        let (_tmp, mem) = temp_sqlite();
        assert_eq!(mem.name(), "sqlite");
    }

    #[tokio::test]
    async fn sqlite_health() {
        let (_tmp, mem) = temp_sqlite();
        assert!(mem.health_check().await);
    }

    #[tokio::test]
    async fn sqlite_store_and_get() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("user_lang", "Prefers Rust", MemoryCategory::Core, None)
            .await
            .unwrap();

        let entry = mem.get("user_lang").await.unwrap();
        assert!(entry.is_some());
        let entry = entry.unwrap();
        assert_eq!(entry.key, "user_lang");
        assert_eq!(entry.content, "Prefers Rust");
        assert_eq!(entry.category, MemoryCategory::Core);
    }

    #[tokio::test]
    async fn sqlite_store_upsert() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("pref", "likes Rust", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("pref", "loves Rust", MemoryCategory::Core, None)
            .await
            .unwrap();

        let entry = mem.get("pref").await.unwrap().unwrap();
        assert_eq!(entry.content, "loves Rust");
        assert_eq!(mem.count().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn sqlite_recall_keyword() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("a", "Rust is fast and safe", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("b", "Python is interpreted", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store(
            "c",
            "Rust has zero-cost abstractions",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();

        let results = mem.recall("Rust", 10, None, None, None).await.unwrap();
        assert_eq!(results.len(), 2);
        assert!(
            results
                .iter()
                .all(|r| r.content.to_lowercase().contains("rust"))
        );
    }

    #[tokio::test]
    async fn sqlite_recall_for_agents_does_not_lose_allowed_rows_behind_disallowed_matches() {
        let (_tmp, mem) = temp_sqlite();
        let alpha = mem.ensure_agent_uuid("alpha").await.unwrap();
        let rogue = mem.ensure_agent_uuid("rogue").await.unwrap();

        for idx in 0..12 {
            mem.store_with_agent(
                &format!("rogue-{idx}"),
                "needle disallowed row",
                MemoryCategory::Core,
                None,
                None,
                None,
                Some(&rogue),
            )
            .await
            .unwrap();
        }
        mem.store_with_agent(
            "alpha-allowed",
            "needle allowed row",
            MemoryCategory::Core,
            None,
            None,
            None,
            Some(&alpha),
        )
        .await
        .unwrap();

        let results = mem
            .recall_for_agents(&[alpha.as_str()], "needle", 1, None, None, None)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].key, "alpha-allowed");
    }

    #[tokio::test]
    async fn sqlite_purge_agent_deletes_only_that_agents_rows() {
        let (_tmp, mem) = temp_sqlite();
        let alpha = mem.ensure_agent_uuid("alpha").await.unwrap();
        let rogue = mem.ensure_agent_uuid("rogue").await.unwrap();

        for idx in 0..3 {
            mem.store_with_agent(
                &format!("alpha-{idx}"),
                "alpha row",
                MemoryCategory::Core,
                None,
                None,
                None,
                Some(&alpha),
            )
            .await
            .unwrap();
        }
        for idx in 0..2 {
            mem.store_with_agent(
                &format!("rogue-{idx}"),
                "rogue row",
                MemoryCategory::Core,
                None,
                None,
                None,
                Some(&rogue),
            )
            .await
            .unwrap();
        }
        assert_eq!(mem.count().await.unwrap(), 5);

        // Purge by ALIAS (not UUID). The regression: purge_agent bound the
        // alias straight into the agent_id column, matched zero rows, and
        // returned Ok(0) — so deleting an agent silently kept its memories.
        // The fix resolves alias → id and must delete exactly alpha's rows.
        let purged = mem.purge_agent("alpha").await.unwrap();
        assert_eq!(purged, 3, "purge_agent must delete exactly alpha's rows");
        assert_eq!(mem.count().await.unwrap(), 2, "rogue's rows must survive");

        // Unknown alias → NULL id subselect → deletes nothing, returns 0.
        let purged_ghost = mem.purge_agent("ghost").await.unwrap();
        assert_eq!(purged_ghost, 0);
        assert_eq!(mem.count().await.unwrap(), 2);
    }

    #[tokio::test]
    async fn sqlite_rename_agent_repoints_rows_under_new_alias() {
        let (_tmp, mem) = temp_sqlite();
        let alpha = mem.ensure_agent_uuid("alpha").await.unwrap();
        for idx in 0..3 {
            mem.store_with_agent(
                &format!("alpha-{idx}"),
                "alpha row",
                MemoryCategory::Core,
                None,
                None,
                None,
                Some(&alpha),
            )
            .await
            .unwrap();
        }

        // Rename alpha → beta: memory rows ride the UUID, so this updates exactly
        // one `agents` row and the rows now resolve under the new alias.
        let renamed = mem.rename_agent("alpha", "beta").await.unwrap();
        assert_eq!(renamed, 1, "exactly one agents row re-aliased");

        // The rows now resolve under `beta`, and `alpha` resolves to nothing.
        assert_eq!(mem.export_agent("beta").await.unwrap().len(), 3);
        assert_eq!(mem.export_agent("alpha").await.unwrap().len(), 0);
        assert_eq!(mem.count().await.unwrap(), 3, "no rows lost on rename");

        // Unknown source → nothing updated.
        assert_eq!(mem.rename_agent("ghost", "phantom").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn sqlite_rename_agent_reclaims_orphan_and_refuses_live_collision() {
        let (_tmp, mem) = temp_sqlite();
        let alpha = mem.ensure_agent_uuid("alpha").await.unwrap();
        mem.store_with_agent(
            "a-0",
            "alpha row",
            MemoryCategory::Core,
            None,
            None,
            None,
            Some(&alpha),
        )
        .await
        .unwrap();

        // Simulate a prior delete of `beta`: its memories were purged but the
        // agents row survives (delete never removes it) — an orphan in the
        // UNIQUE alias slot. A bare UPDATE alpha→beta would hit the constraint.
        let _beta = mem.ensure_agent_uuid("beta").await.unwrap();
        assert_eq!(mem.purge_agent("beta").await.unwrap(), 0); // no memories anyway
        // Rename succeeds: the orphan `beta` row is dropped, alpha→beta proceeds.
        assert_eq!(mem.rename_agent("alpha", "beta").await.unwrap(), 1);
        assert_eq!(mem.export_agent("beta").await.unwrap().len(), 1);
        assert_eq!(mem.export_agent("alpha").await.unwrap().len(), 0);

        // Now `beta` has a live memory. Renaming another agent ONTO it must
        // refuse (we won't silently merge two agents' memories).
        let gamma = mem.ensure_agent_uuid("gamma").await.unwrap();
        mem.store_with_agent(
            "g-0",
            "gamma row",
            MemoryCategory::Core,
            None,
            None,
            None,
            Some(&gamma),
        )
        .await
        .unwrap();
        let err = mem.rename_agent("gamma", "beta").await.unwrap_err();
        assert!(
            err.to_string().contains("refusing to merge"),
            "expected merge-refusal, got: {err}"
        );
        // Nothing changed: both still resolve under their own aliases.
        assert_eq!(mem.export_agent("beta").await.unwrap().len(), 1);
        assert_eq!(mem.export_agent("gamma").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn sqlite_export_agent_returns_only_that_agents_rows() {
        let (_tmp, mem) = temp_sqlite();
        let alpha = mem.ensure_agent_uuid("alpha").await.unwrap();
        let rogue = mem.ensure_agent_uuid("rogue").await.unwrap();
        for idx in 0..3 {
            mem.store_with_agent(
                &format!("alpha-{idx}"),
                "alpha row",
                MemoryCategory::Core,
                None,
                None,
                None,
                Some(&alpha),
            )
            .await
            .unwrap();
        }
        mem.store_with_agent(
            "rogue-0",
            "rogue row",
            MemoryCategory::Core,
            None,
            None,
            None,
            Some(&rogue),
        )
        .await
        .unwrap();

        let exported = mem.export_agent("alpha").await.unwrap();
        assert_eq!(exported.len(), 3, "export only alpha's rows");
        assert!(exported.iter().all(|e| e.key.starts_with("alpha-")));
        assert_eq!(mem.export_agent("rogue").await.unwrap().len(), 1);
        assert!(mem.export_agent("ghost").await.unwrap().is_empty());
        // export does NOT delete.
        assert_eq!(mem.count().await.unwrap(), 4);
    }

    #[tokio::test]
    async fn sqlite_recall_multi_keyword() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("a", "Rust is fast", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("b", "Rust is safe and fast", MemoryCategory::Core, None)
            .await
            .unwrap();

        let results = mem.recall("fast safe", 10, None, None, None).await.unwrap();
        assert!(!results.is_empty());
        // Entry with both keywords should score higher
        assert!(results[0].content.contains("safe") && results[0].content.contains("fast"));
    }

    #[tokio::test]
    async fn sqlite_recall_no_match() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("a", "Rust rocks", MemoryCategory::Core, None)
            .await
            .unwrap();
        let results = mem
            .recall("javascript", 10, None, None, None)
            .await
            .unwrap();
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn sqlite_forget() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("temp", "temporary data", MemoryCategory::Conversation, None)
            .await
            .unwrap();
        assert_eq!(mem.count().await.unwrap(), 1);

        let removed = mem.forget("temp").await.unwrap();
        assert!(removed);
        assert_eq!(mem.count().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn sqlite_forget_nonexistent() {
        let (_tmp, mem) = temp_sqlite();
        let removed = mem.forget("nope").await.unwrap();
        assert!(!removed);
    }

    #[tokio::test]
    async fn sqlite_list_all() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("a", "one", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("b", "two", MemoryCategory::Daily, None)
            .await
            .unwrap();
        mem.store("c", "three", MemoryCategory::Conversation, None)
            .await
            .unwrap();

        let all = mem.list(None, None).await.unwrap();
        assert_eq!(all.len(), 3);
    }

    #[tokio::test]
    async fn sqlite_list_by_category() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("a", "core1", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("b", "core2", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("c", "daily1", MemoryCategory::Daily, None)
            .await
            .unwrap();

        let core = mem.list(Some(&MemoryCategory::Core), None).await.unwrap();
        assert_eq!(core.len(), 2);

        let daily = mem.list(Some(&MemoryCategory::Daily), None).await.unwrap();
        assert_eq!(daily.len(), 1);
    }

    #[tokio::test]
    async fn sqlite_count_empty() {
        let (_tmp, mem) = temp_sqlite();
        assert_eq!(mem.count().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn sqlite_get_nonexistent() {
        let (_tmp, mem) = temp_sqlite();
        assert!(mem.get("nope").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn sqlite_db_persists() {
        let tmp = TempDir::new().unwrap();

        {
            let mem = SqliteMemory::new("test", tmp.path()).unwrap();
            mem.store("persist", "I survive restarts", MemoryCategory::Core, None)
                .await
                .unwrap();
        }

        // Reopen
        let mem2 = SqliteMemory::new("test", tmp.path()).unwrap();
        let entry = mem2.get("persist").await.unwrap();
        assert!(entry.is_some());
        assert_eq!(entry.unwrap().content, "I survive restarts");
    }

    #[tokio::test]
    async fn sqlite_category_roundtrip() {
        let (_tmp, mem) = temp_sqlite();
        let categories = [
            MemoryCategory::Core,
            MemoryCategory::Daily,
            MemoryCategory::Conversation,
            MemoryCategory::Custom("project".into()),
        ];

        for (i, cat) in categories.iter().enumerate() {
            mem.store(&format!("k{i}"), &format!("v{i}"), cat.clone(), None)
                .await
                .unwrap();
        }

        for (i, cat) in categories.iter().enumerate() {
            let entry = mem.get(&format!("k{i}")).await.unwrap().unwrap();
            assert_eq!(&entry.category, cat);
        }
    }

    // ── FTS5 search tests ────────────────────────────────────────

    #[tokio::test]
    async fn fts5_bm25_ranking() {
        let (_tmp, mem) = temp_sqlite();
        mem.store(
            "a",
            "Rust is a systems programming language",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();
        mem.store(
            "b",
            "Python is great for scripting",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();
        mem.store(
            "c",
            "Rust and Rust and Rust everywhere",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();

        let results = mem.recall("Rust", 10, None, None, None).await.unwrap();
        assert!(results.len() >= 2);
        // All results should contain "Rust"
        for r in &results {
            assert!(
                r.content.to_lowercase().contains("rust"),
                "Expected 'rust' in: {}",
                r.content
            );
        }
    }

    #[tokio::test]
    async fn fts5_multi_word_query() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("a", "The quick brown fox jumps", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("b", "A lazy dog sleeps", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("c", "The quick dog runs fast", MemoryCategory::Core, None)
            .await
            .unwrap();

        let results = mem.recall("quick dog", 10, None, None, None).await.unwrap();
        assert!(!results.is_empty());
        // "The quick dog runs fast" matches both terms
        assert!(results[0].content.contains("quick"));
    }

    #[tokio::test]
    async fn recall_empty_query_returns_recent_entries() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("a", "data", MemoryCategory::Core, None)
            .await
            .unwrap();
        // Empty query = time-only mode: returns recent entries
        let results = mem.recall("", 10, None, None, None).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].key, "a");
    }

    #[tokio::test]
    async fn recall_whitespace_query_returns_recent_entries() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("a", "data", MemoryCategory::Core, None)
            .await
            .unwrap();
        // Whitespace-only query = time-only mode: returns recent entries
        let results = mem.recall("   ", 10, None, None, None).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].key, "a");
    }

    #[tokio::test]
    async fn recall_star_query_returns_recent_entries() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("a", "first memory", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("b", "second memory", MemoryCategory::Core, None)
            .await
            .unwrap();

        let results = mem.recall("*", 10, None, None, None).await.unwrap();
        assert_eq!(results.len(), 2);
        assert!(results.iter().any(|entry| entry.key == "a"));
        assert!(results.iter().any(|entry| entry.key == "b"));
    }

    // ── Embedding cache tests ────────────────────────────────────

    #[test]
    fn content_hash_deterministic() {
        let h1 = SqliteMemory::content_hash("hello world");
        let h2 = SqliteMemory::content_hash("hello world");
        assert_eq!(h1, h2);
    }

    #[test]
    fn content_hash_different_inputs() {
        let h1 = SqliteMemory::content_hash("hello");
        let h2 = SqliteMemory::content_hash("world");
        assert_ne!(h1, h2);
    }

    // ── Schema tests ─────────────────────────────────────────────

    #[tokio::test]
    async fn schema_has_fts5_table() {
        let (_tmp, mem) = temp_sqlite();
        let conn = mem.conn.lock();
        // FTS5 table should exist
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='memories_fts'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn schema_has_embedding_cache() {
        let (_tmp, mem) = temp_sqlite();
        let conn = mem.conn.lock();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='embedding_cache'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn schema_memories_has_embedding_column() {
        let (_tmp, mem) = temp_sqlite();
        let conn = mem.conn.lock();
        // Check that embedding column exists by querying it
        let result = conn.execute_batch("SELECT embedding FROM memories LIMIT 0");
        assert!(result.is_ok());
    }

    // ── FTS5 sync trigger tests ──────────────────────────────────

    #[tokio::test]
    async fn fts5_syncs_on_insert() {
        let (_tmp, mem) = temp_sqlite();
        mem.store(
            "test_key",
            "unique_searchterm_xyz",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();

        let conn = mem.conn.lock();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH '\"unique_searchterm_xyz\"'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn fts5_syncs_on_delete() {
        let (_tmp, mem) = temp_sqlite();
        mem.store(
            "del_key",
            "deletable_content_abc",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();
        mem.forget("del_key").await.unwrap();

        let conn = mem.conn.lock();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH '\"deletable_content_abc\"'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn fts5_syncs_on_update() {
        let (_tmp, mem) = temp_sqlite();
        mem.store(
            "upd_key",
            "original_content_111",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();
        mem.store("upd_key", "updated_content_222", MemoryCategory::Core, None)
            .await
            .unwrap();

        let conn = mem.conn.lock();
        // Old content should not be findable
        let old: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH '\"original_content_111\"'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(old, 0);

        // New content should be findable
        let new: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH '\"updated_content_222\"'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(new, 1);
    }

    // ── Open timeout tests ────────────────────────────────────────

    #[test]
    fn open_with_timeout_succeeds_when_fast() {
        let tmp = TempDir::new().unwrap();
        let embedder = Arc::new(zeroclaw_providers::embedding::NoopEmbedding);
        let mem = SqliteMemory::with_embedder(
            "test",
            tmp.path(),
            embedder,
            0.7,
            0.3,
            1000,
            Some(5),
            SearchMode::default(),
        );
        assert!(
            mem.is_ok(),
            "open with 5s timeout should succeed on fast path"
        );
        assert_eq!(mem.unwrap().name(), "sqlite");
    }

    #[tokio::test]
    async fn open_with_timeout_store_recall_unchanged() {
        let tmp = TempDir::new().unwrap();
        let mem = SqliteMemory::with_embedder(
            "test",
            tmp.path(),
            Arc::new(zeroclaw_providers::embedding::NoopEmbedding),
            0.7,
            0.3,
            1000,
            Some(2),
            SearchMode::default(),
        )
        .unwrap();
        mem.store(
            "timeout_key",
            "value with timeout",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();
        let entry = mem.get("timeout_key").await.unwrap().unwrap();
        assert_eq!(entry.content, "value with timeout");
    }

    // ── Graceful degrade on embedding failure ────────────────────

    /// Embedder that advertises a real dimension but always fails to embed,
    /// simulating a provider 404/401/outage (e.g. a wrong or revoked embedding
    /// key — exactly the live failure that silently dropped 6 days of writes).
    struct FailingEmbedding;

    #[async_trait::async_trait]
    impl zeroclaw_api::embedding::EmbeddingProvider for FailingEmbedding {
        fn name(&self) -> &str {
            "failing"
        }
        fn dimensions(&self) -> usize {
            1536
        }
        async fn embed(&self, _texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
            anyhow::bail!("Embedding API error 404 Not Found — \"Requested entity was not found.\"")
        }
    }

    #[tokio::test]
    async fn store_degrades_gracefully_when_embedding_fails() {
        let tmp = TempDir::new().unwrap();
        let mem = SqliteMemory::with_embedder(
            "test",
            tmp.path(),
            Arc::new(FailingEmbedding),
            0.7,
            0.3,
            1000,
            None,
            SearchMode::default(),
        )
        .unwrap();

        // A failing embedder must NOT cost us the write. The row has to persist
        // with a NULL vector rather than the whole store aborting — that abort
        // was the data-loss bug. `reindex` can backfill the vector later.
        mem.store(
            "survives",
            "this content must be retained",
            MemoryCategory::Core,
            None,
        )
        .await
        .expect("store must succeed even when the embedder fails");

        assert_eq!(mem.count().await.unwrap(), 1, "row must be persisted");
        let entry = mem.get("survives").await.unwrap().unwrap();
        assert_eq!(entry.content, "this content must be retained");
    }

    #[tokio::test]
    async fn hybrid_recall_keeps_keyword_results_when_embedding_fails() {
        let tmp = TempDir::new().unwrap();
        let mem = SqliteMemory::with_embedder(
            "test",
            tmp.path(),
            Arc::new(FailingEmbedding),
            0.7,
            0.3,
            1000,
            None,
            SearchMode::Hybrid,
        )
        .unwrap();
        mem.store(
            "budget",
            "the quarterly budget review is on Friday",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();

        let hits = mem
            .recall("budget review", 5, None, None, None)
            .await
            .expect("recall must not fail when only the embedder does");
        assert!(
            hits.iter().any(|entry| entry.key == "budget"),
            "keyword match must survive an embedder failure: {hits:?}"
        );
    }

    #[tokio::test]
    async fn embedding_only_recall_still_reports_an_embedder_failure() {
        let tmp = TempDir::new().unwrap();
        let mem = SqliteMemory::with_embedder(
            "test",
            tmp.path(),
            Arc::new(FailingEmbedding),
            0.7,
            0.3,
            1000,
            None,
            SearchMode::Embedding,
        )
        .unwrap();

        assert!(mem.recall("anything", 5, None, None, None).await.is_err());
    }

    // ── Embedder hot-swap────────────────────────────────

    /// A working embedder double that returns a fixed-length vector (each
    /// element = `fill`, so the source embedder is identifiable) and counts its
    /// embed calls — makes a swap observable on the real read path, network-free.
    struct StubEmbedding {
        dims: usize,
        fill: f32,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl StubEmbedding {
        fn new(dims: usize, fill: f32) -> Self {
            Self {
                dims,
                fill,
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }
        }
    }

    #[async_trait::async_trait]
    impl zeroclaw_api::embedding::EmbeddingProvider for StubEmbedding {
        fn name(&self) -> &str {
            "stub"
        }
        fn dimensions(&self) -> usize {
            self.dims
        }
        async fn embed(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
            self.calls
                .fetch_add(texts.len(), std::sync::atomic::Ordering::SeqCst);
            Ok(texts.iter().map(|_| vec![self.fill; self.dims]).collect())
        }
    }

    /// Records every text it is asked to embed, so a test can see exactly
    /// which strings reach the embedding model.
    struct RecordingEmbedding {
        texts: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl zeroclaw_api::embedding::EmbeddingProvider for RecordingEmbedding {
        fn name(&self) -> &str {
            "recording"
        }
        fn dimensions(&self) -> usize {
            4
        }
        async fn embed(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
            self.texts
                .lock()
                .extend(texts.iter().map(|text| (*text).to_string()));
            Ok(texts.iter().map(|_| vec![0.5_f32; 4]).collect())
        }
    }

    fn recording_sqlite(
        dir: &Path,
        prefix: Option<&str>,
    ) -> (SqliteMemory, Arc<Mutex<Vec<String>>>) {
        let texts = Arc::new(Mutex::new(Vec::new()));
        let mem = SqliteMemory::with_embedder(
            "test",
            dir,
            Arc::new(RecordingEmbedding {
                texts: Arc::clone(&texts),
            }),
            0.7,
            0.3,
            1000,
            None,
            SearchMode::Hybrid,
        )
        .unwrap()
        .with_query_prefix(prefix.map(str::to_string));
        (mem, texts)
    }

    #[tokio::test]
    async fn query_prefix_reaches_the_query_and_never_stored_content() {
        let tmp = TempDir::new().unwrap();
        let (mem, texts) = recording_sqlite(tmp.path(), Some("query: "));

        mem.store("car", "red car", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.recall("red car", 5, None, None, None).await.unwrap();

        // The stored memory is embedded as written; the query carries the
        // prefix, and because the cache keys on the embedded text it is a
        // fresh embedding rather than the stored memory's vector.
        assert_eq!(
            *texts.lock(),
            vec!["red car".to_string(), "query: red car".to_string()]
        );

        // A repeated query is served from the cache under its prefixed text.
        mem.recall("red car", 5, None, None, None).await.unwrap();
        assert_eq!(texts.lock().len(), 2);
    }

    #[tokio::test]
    async fn without_a_query_prefix_query_and_content_share_the_cache() {
        let tmp = TempDir::new().unwrap();
        let (mem, texts) = recording_sqlite(tmp.path(), Some(""));

        mem.store("car", "red car", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.recall("red car", 5, None, None, None).await.unwrap();

        // Unchanged behaviour: an empty prefix is no prefix, and the query
        // reuses the cached vector of identical stored text.
        assert_eq!(*texts.lock(), vec!["red car".to_string()]);
    }

    #[tokio::test]
    async fn refresh_embedder_takes_effect_on_live_handle() {
        let (_tmp, mem) = temp_sqlite(); // constructed with NoopEmbedding (dims 0)

        assert!(
            mem.get_or_compute_embedding("hello")
                .await
                .unwrap()
                .is_none(),
            "Noop embedder must short-circuit to no vector"
        );

        mem.swap_embedder(Arc::new(StubEmbedding::new(4, 0.1)));

        let embedding = mem
            .get_or_compute_embedding("hello")
            .await
            .unwrap()
            .expect("swapped-in embedder must now produce a vector");
        assert_eq!(embedding.len(), 4, "vector must come from the new embedder");
    }

    #[tokio::test]
    async fn swap_embedder_invalidates_stale_embedding_cache() {
        let tmp = TempDir::new().unwrap();
        let first = Arc::new(StubEmbedding::new(4, 0.1));
        let first_calls = Arc::clone(&first.calls);
        let mem = SqliteMemory::with_embedder(
            "test",
            tmp.path(),
            first,
            0.7,
            0.3,
            1000,
            None,
            SearchMode::default(),
        )
        .unwrap();

        // Prime the cache with the first provider's vector.
        let v1 = mem.get_or_compute_embedding("same text").await.unwrap();
        assert_eq!(v1.unwrap(), vec![0.1_f32; 4]);
        // Second call for identical content is served from cache (no new embed).
        let _ = mem.get_or_compute_embedding("same text").await.unwrap();
        assert_eq!(
            first_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "identical content must hit the cache, not re-embed"
        );

        // Swap to a different provider (distinct fill so its output is unique).
        let second = Arc::new(StubEmbedding::new(4, 0.9));
        let second_calls = Arc::clone(&second.calls);
        mem.swap_embedder(second);

        // Same content again: must re-embed through the NEW provider, not return
        // the stale cached 0.1 vector.
        let v2 = mem.get_or_compute_embedding("same text").await.unwrap();
        assert_eq!(
            v2.unwrap(),
            vec![0.9_f32; 4],
            "post-swap embed must use the new provider, not the stale cache"
        );
        assert_eq!(
            second_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "cache must have been invalidated so the new provider is called"
        );
    }

    #[tokio::test]
    async fn swap_embedder_ignores_late_cache_writes() -> anyhow::Result<()> {
        use std::sync::atomic::Ordering;

        let (_tmp, mem) = temp_sqlite();
        let first = Arc::new(PausedKeyedEmbedding::default());
        let next = Arc::new(StubEmbedding::new(4, 0.9));
        mem.swap_embedder(first.clone());

        let swap = async {
            first.started.notified().await;
            mem.swap_embedder(next.clone());
            let fresh = mem.get_or_compute_embedding(OLD_TEXT).await;
            first.resume.notify_one();
            fresh
        };
        let (late, fresh) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(mem.get_or_compute_embedding(OLD_TEXT), swap)
        })
        .await?;
        let fresh = fresh?;
        assert_eq!(fresh, Some(vec![0.9; 4]));
        assert_eq!(late?, Some(vec![1.0, 0.0, 0.0, 0.0]));

        assert_eq!(mem.get_or_compute_embedding(OLD_TEXT).await?, fresh);
        assert_eq!(next.calls.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[test]
    fn refresh_embedder_rebuilds_from_resolved_settings() {
        let (_tmp, mem) = temp_sqlite(); // NoopEmbedding, dims 0
        assert_eq!(mem.embedder_dimensions(), 0);

        Memory::refresh_embedder(
            &mem,
            "openai",
            Some("sk-test"),
            "text-embedding-3-small",
            1536,
        );

        assert_eq!(
            mem.embedder_dimensions(),
            1536,
            "refresh_embedder must install the resolved provider's embedder"
        );
    }

    // --- Durable-global recall across sessions (vector scope) ---

    /// Marker token routed to its own embedding axis by [`KeyedEmbedding`].
    const KEYED_MARKER: &str = "orbital";

    /// Deterministic content-keyed embedder: texts containing
    /// [`KEYED_MARKER`] map to one axis, everything else to an orthogonal
    /// axis, so vector-stage relevance is controllable without a network.
    struct KeyedEmbedding;

    #[async_trait::async_trait]
    impl zeroclaw_api::embedding::EmbeddingProvider for KeyedEmbedding {
        fn name(&self) -> &str {
            "keyed"
        }
        fn dimensions(&self) -> usize {
            4
        }
        async fn embed(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
            Ok(texts
                .iter()
                .map(|text| {
                    if text.contains(KEYED_MARKER) {
                        vec![1.0, 0.0, 0.0, 0.0]
                    } else {
                        vec![0.0, 1.0, 0.0, 0.0]
                    }
                })
                .collect())
        }
    }

    fn temp_sqlite_keyed() -> (TempDir, SqliteMemory) {
        let tmp = TempDir::new().unwrap();
        let mem = SqliteMemory::with_embedder(
            "test",
            tmp.path(),
            Arc::new(KeyedEmbedding),
            0.7,
            0.3,
            1000,
            None,
            SearchMode::default(),
        )
        .unwrap();
        (tmp, mem)
    }

    /// Deterministic test embedder for a keyword-only result alongside an
    /// unrelated weak vector-only result.
    struct MissingModalityEmbedding;

    #[async_trait::async_trait]
    impl zeroclaw_api::embedding::EmbeddingProvider for MissingModalityEmbedding {
        fn name(&self) -> &str {
            "missing-modality"
        }
        fn dimensions(&self) -> usize {
            2
        }
        async fn embed(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
            Ok(texts
                .iter()
                .map(|text| {
                    if *text == "needle query-axis" {
                        vec![1.0, 0.0]
                    } else if text.contains("weak-vector") {
                        vec![0.1, 0.994_987_4]
                    } else {
                        vec![0.0, 1.0]
                    }
                })
                .collect())
        }
    }

    fn temp_sqlite_missing_modality() -> (TempDir, SqliteMemory) {
        let tmp = TempDir::new().unwrap();
        let mem = SqliteMemory::with_embedder(
            "test",
            tmp.path(),
            Arc::new(MissingModalityEmbedding),
            0.7,
            0.3,
            1000,
            None,
            SearchMode::default(),
        )
        .unwrap();
        (tmp, mem)
    }

    /// Repro shape from the 2026-07-09 injection-scope finding: with
    /// embeddings live, a session-scoped recall (what per-turn injection
    /// issues) must surface a global core fact written outside the session,
    /// while other sessions' bound rows stay excluded.
    #[tokio::test]
    async fn session_scoped_recall_includes_durable_global_rows_when_vector_live() {
        let (_tmp, mem) = temp_sqlite_keyed();
        mem.store(
            "vault_fact",
            "the orbital vault passphrase is quokka-vellum",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();
        mem.store(
            "daily_note",
            "orbital vault rotation happens daily",
            MemoryCategory::Daily,
            None,
        )
        .await
        .unwrap();
        mem.store(
            "other_chat",
            "we discussed the orbital vault in another chat",
            MemoryCategory::Conversation,
            Some("other-session"),
        )
        .await
        .unwrap();
        mem.store(
            "bound_core",
            "orbital vault detail bound to its origin session",
            MemoryCategory::Core,
            Some("other-session"),
        )
        .await
        .unwrap();
        mem.store(
            "custom_global",
            "orbital vault note in a custom bucket",
            MemoryCategory::Custom("notes".into()),
            None,
        )
        .await
        .unwrap();
        mem.store(
            "this_chat",
            "current chat about the orbital vault",
            MemoryCategory::Conversation,
            Some("sess-1"),
        )
        .await
        .unwrap();

        let hits = mem
            .recall("orbital vault", 10, Some("sess-1"), None, None)
            .await
            .unwrap();
        let keys: Vec<&str> = hits.iter().map(|e| e.key.as_str()).collect();
        assert!(
            keys.contains(&"vault_fact"),
            "global core row must reach session-scoped vector recall, got {keys:?}"
        );
        assert!(
            keys.contains(&"daily_note"),
            "global daily row must reach session-scoped vector recall, got {keys:?}"
        );
        assert!(
            keys.contains(&"this_chat"),
            "current-session rows must keep working, got {keys:?}"
        );
        assert!(
            !keys.contains(&"other_chat"),
            "other sessions' conversation rows must stay excluded, got {keys:?}"
        );
        assert!(
            !keys.contains(&"bound_core"),
            "session-bound core rows must stay session-scoped, got {keys:?}"
        );
        assert!(
            !keys.contains(&"custom_global"),
            "custom categories are outside the durable-global carve-out, got {keys:?}"
        );
    }

    /// The vector stage's SQL predicate itself: a session filter admits
    /// session-NULL core/daily rows and nothing else beyond the session.
    #[tokio::test]
    async fn vector_search_session_filter_admits_durable_global_rows_only() {
        let (_tmp, mem) = temp_sqlite_keyed();
        for (key, category, session) in [
            ("global_core", MemoryCategory::Core, None),
            ("global_daily", MemoryCategory::Daily, None),
            ("bound_core", MemoryCategory::Core, Some("other-session")),
            ("session_row", MemoryCategory::Conversation, Some("sess-1")),
            (
                "global_custom",
                MemoryCategory::Custom("notes".into()),
                None,
            ),
        ] {
            mem.store(key, "orbital telemetry", category, session)
                .await
                .unwrap();
        }
        let mut id_to_key = std::collections::HashMap::new();
        for key in [
            "global_core",
            "global_daily",
            "bound_core",
            "session_row",
            "global_custom",
        ] {
            let entry = mem.get(key).await.unwrap().unwrap();
            id_to_key.insert(entry.id, key);
        }
        let query_embedding = mem
            .get_or_compute_embedding("orbital telemetry")
            .await
            .unwrap()
            .unwrap();

        let conn = mem.conn.lock();
        let hits =
            SqliteMemory::vector_search(&conn, &query_embedding, 10, None, Some("sess-1")).unwrap();
        let mut keys: Vec<&str> = hits
            .iter()
            .map(|(id, _)| *id_to_key.get(id).unwrap())
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec!["global_core", "global_daily", "session_row"],
            "session filter must admit exactly the session's rows plus session-NULL core/daily"
        );
    }

    /// With the stock Noop embedder (vector stage never runs), session-scoped
    /// recall keeps the strict legacy filter (global core rows stay out) and
    /// batch-max normalizes keyword scores onto [0, 1] so downstream relevance
    /// thresholding and the injection rerank stage see one calibrated scale.
    #[tokio::test]
    async fn noop_embedder_session_recall_keeps_strict_filter_and_normalizes_scores() {
        let (_tmp, mem) = temp_sqlite();
        mem.store(
            "vault_fact",
            "the orbital vault passphrase is quokka-vellum",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();
        mem.store(
            "this_chat",
            "current chat about the orbital vault",
            MemoryCategory::Conversation,
            Some("sess-1"),
        )
        .await
        .unwrap();
        mem.store(
            "this_chat_2",
            "second orbital note: the vault door code rotated again in the orbital bay",
            MemoryCategory::Conversation,
            Some("sess-1"),
        )
        .await
        .unwrap();

        let hits = mem
            .recall("orbital vault", 10, Some("sess-1"), None, None)
            .await
            .unwrap();
        assert_eq!(
            hits.len(),
            2,
            "strict session filter must hold on the BM25-only path"
        );
        let mut keys: Vec<&str> = hits.iter().map(|e| e.key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["this_chat", "this_chat_2"]);

        // Multi-entry normalization: BM25-only scores are batch-max normalized
        // onto [0, 1] (dividing each raw negated BM25 by the batch maximum) so
        // downstream relevance thresholding and the injection rerank stage see
        // one calibrated scale. The recall FTS batch and the probe below both
        // request limit*2 = 20, so they share the batch maximum.
        let raw = {
            let conn = mem.conn.lock();
            SqliteMemory::fts5_search(&conn, "orbital vault", 20).unwrap()
        };
        assert!(
            hits.len() > 1,
            "normalization assertion needs multiple surviving entries"
        );
        let max_raw = raw.iter().map(|(_, score)| *score).fold(0.0_f32, f32::max);
        assert!(
            max_raw > 0.0,
            "the batch maximum BM25 magnitude must be positive"
        );
        for hit in &hits {
            let (_, raw_score) = raw
                .iter()
                .find(|(id, _)| *id == hit.id)
                .expect("recalled row must come from the FTS stage");
            let got = hit.score.expect("BM25-only recall carries a score");
            let expected = f64::from(*raw_score / max_raw);
            assert!(
                (got - expected).abs() < 1e-6,
                "BM25-only scores are batch-max normalized for {}: got {got}, expected {expected}",
                hit.key
            );
            assert!(
                (0.0..=1.0).contains(&got),
                "normalized score is within [0, 1] for {}: {got}",
                hit.key
            );
        }
    }

    #[test]
    fn fts5_match_query_dedupes_and_caps_terms() {
        let repeated = (0..5_000)
            .map(|i| format!("Token{}", i % 16))
            .collect::<Vec<_>>()
            .join(" ");
        let query = SqliteMemory::build_fts5_match_query(&repeated);
        assert_eq!(
            query.matches(" OR ").count() + 1,
            16,
            "ASCII case-insensitive duplicates collapse to one OR term each: {query}"
        );

        let mixed = SqliteMemory::build_fts5_match_query("Alpha alpha ALPHA beta");
        assert_eq!(mixed, "\"Alpha\" OR \"beta\"");

        let many = (0..1_000)
            .map(|i| format!("term{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let capped = SqliteMemory::build_fts5_match_query(&many);
        assert_eq!(
            capped.matches(" OR ").count() + 1,
            MAX_FTS5_QUERY_TERMS,
            "OR term chain must stop at the cap"
        );

        assert_eq!(
            SqliteMemory::build_fts5_match_query("prefix* \"quoted\""),
            "\"prefix\"* OR \"\"\"quoted\"\"\"",
            "fts5_term_query quoting and prefix wildcard must stay intact"
        );
    }

    #[tokio::test]
    async fn repeated_attachment_preview_recall_completes_and_does_not_block_store() {
        let (_tmp, mem) = temp_sqlite();
        for i in 0..32 {
            mem.store(
                &format!("preview_match_{i}"),
                &format!("repeated preview token alpha beta row {i}"),
                MemoryCategory::Core,
                None,
            )
            .await
            .unwrap();
        }
        let preview = format!(
            "summarize [FILE:notes.txt]\n```txt\n{}\n```",
            "repeated preview token alpha beta ".repeat(1_600)
        );
        assert!(preview.len() > 50_000, "preview fixture must be ~50KB");

        let recall = mem.recall(&preview, 10, None, None, None);
        let store = mem.store(
            "saved_during_recall",
            "concurrent write while recall runs",
            MemoryCategory::Core,
            None,
        );
        let (recalled, stored) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(recall, store)
        })
        .await
        .expect("a giant attachment preview must not stall recall or block a concurrent store");
        let recalled = recalled.unwrap();
        stored.unwrap();
        assert!(
            !recalled.is_empty(),
            "the matching preview rows must exercise BM25 scoring"
        );
        assert_eq!(
            mem.get("saved_during_recall")
                .await
                .unwrap()
                .unwrap()
                .content,
            "concurrent write while recall runs"
        );
    }

    /// With keyword reach on, a session-scoped recall on the BM25-only path
    /// also returns durable global rows (session-less `core`/`daily`), while
    /// another session's rows and session-less rows of other categories stay
    /// out.
    #[tokio::test]
    async fn keyword_global_reach_admits_durable_global_rows_without_embeddings() {
        let tmp = TempDir::new().unwrap();
        let mem = SqliteMemory::new("test", tmp.path())
            .unwrap()
            .with_keyword_global_reach(true);
        for (key, content, category, session) in [
            (
                "vault_fact",
                "the orbital vault passphrase is quokka-vellum",
                MemoryCategory::Core,
                None,
            ),
            (
                "vault_day",
                "orbital vault inspection booked for Tuesday",
                MemoryCategory::Daily,
                None,
            ),
            (
                "vault_chat_global",
                "orbital vault chatter with no session",
                MemoryCategory::Conversation,
                None,
            ),
            (
                "this_chat",
                "current chat about the orbital vault",
                MemoryCategory::Conversation,
                Some("sess-1"),
            ),
            (
                "other_chat",
                "another chat about the orbital vault",
                MemoryCategory::Conversation,
                Some("sess-2"),
            ),
            (
                "other_core",
                "orbital vault fact bound to another session",
                MemoryCategory::Core,
                Some("sess-2"),
            ),
        ] {
            mem.store(key, content, category, session).await.unwrap();
        }

        let hits = mem
            .recall("orbital vault", 10, Some("sess-1"), None, None)
            .await
            .unwrap();
        let mut keys: Vec<&str> = hits.iter().map(|e| e.key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["this_chat", "vault_day", "vault_fact"]);
        assert!(
            hits.iter()
                .all(|hit| hit.score.is_some_and(|score| (0.0..=1.0).contains(&score))),
            "keyword scores stay on the normalized [0, 1] scale"
        );
    }

    /// Threshold-scale seam: when the vector stage is live but returns
    /// nothing (query vector orthogonal to every stored row), FTS-only
    /// survivors must be scored on the [0, 1] axis the downstream
    /// cosine-tuned relevance floor expects, not raw BM25.
    #[tokio::test]
    async fn fts_only_survivors_are_normalized_when_vector_stage_is_live() {
        let (_tmp, mem) = temp_sqlite_keyed();
        // No KEYED_MARKER in the stored rows: their embeddings sit on the
        // other axis, so cosine similarity with the query is 0 and the
        // vector stage yields nothing.
        mem.store(
            "kw_one",
            "vault passphrase quokka vellum",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();
        mem.store(
            "kw_two",
            "vault door maintenance log",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();

        let hits = mem
            .recall("orbital vault passphrase", 10, None, None, None)
            .await
            .unwrap();
        assert_eq!(
            hits.len(),
            2,
            "both rows must survive via the keyword stage"
        );
        let top = hits
            .iter()
            .map(|e| e.score.unwrap())
            .fold(f64::MIN, f64::max);
        assert!(
            (top - 1.0).abs() < 1e-6,
            "best FTS-only survivor must map to 1.0 on the unit axis, got {top}"
        );
        assert!(
            hits.iter().all(|e| (0.0..=1.0).contains(&e.score.unwrap())),
            "normalized keyword scores must stay on the [0, 1] axis"
        );
    }

    #[tokio::test]
    async fn keyword_only_score_survives_a_weak_vector_only_candidate() {
        let (_tmp, mem) = temp_sqlite_missing_modality();
        mem.store(
            "exact_keyword",
            "needle exact-keyword",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();

        let without_vector = mem
            .recall("needle query-axis", 10, None, None, None)
            .await
            .unwrap();
        let baseline = without_vector
            .iter()
            .find(|entry| entry.key == "exact_keyword")
            .and_then(|entry| entry.score)
            .expect("the FTS candidate must be recalled without vector candidates");
        assert!((baseline - 1.0).abs() < 1e-6);

        mem.store(
            "weak_vector",
            "weak-vector semantic-only",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();

        let with_vector = mem
            .recall("needle query-axis", 10, None, None, None)
            .await
            .unwrap();
        let score = with_vector
            .iter()
            .find(|entry| entry.key == "exact_keyword")
            .and_then(|entry| entry.score)
            .expect("the FTS candidate must survive alongside a weak vector candidate");
        assert!(
            (score - baseline).abs() < 1e-6,
            "a missing vector modality must not reduce an FTS-only score: baseline={baseline}, with_vector={score}"
        );
        assert!(
            score >= 0.4,
            "the FTS-only candidate must remain above the default relevance floor, got {score}"
        );
    }

    // ── With-embedder constructor test ───────────────────────────

    #[test]
    fn with_embedder_noop() {
        let tmp = TempDir::new().unwrap();
        let embedder = Arc::new(zeroclaw_providers::embedding::NoopEmbedding);
        let mem = SqliteMemory::with_embedder(
            "test",
            tmp.path(),
            embedder,
            0.7,
            0.3,
            1000,
            None,
            SearchMode::default(),
        );
        assert!(mem.is_ok());
        assert_eq!(mem.unwrap().name(), "sqlite");
    }

    // ── Reindex test ─────────────────────────────────────────────

    #[tokio::test]
    async fn reindex_rebuilds_fts() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("r1", "reindex test alpha", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("r2", "reindex test beta", MemoryCategory::Core, None)
            .await
            .unwrap();

        // Reindex should succeed (noop embedder → 0 re-embedded)
        let count = mem.reindex().await.unwrap();
        assert_eq!(count, 0);

        // FTS should still work after rebuild
        let results = mem.recall("reindex", 10, None, None, None).await.unwrap();
        assert_eq!(results.len(), 2);
    }

    #[tokio::test]
    async fn reindex_logs_empty_embedding_responses_and_preserves_rows_for_retry() {
        struct EmptyEmbedding;

        #[async_trait::async_trait]
        impl EmbeddingProvider for EmptyEmbedding {
            fn name(&self) -> &str {
                "empty"
            }
            fn dimensions(&self) -> usize {
                4
            }
            async fn embed(&self, _texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
                Ok(Vec::new())
            }
        }

        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut events = zeroclaw_log::subscribe_or_install();
        let (_tmp, mem) = temp_sqlite();
        mem.store("retry", "retained content", MemoryCategory::Core, None)
            .await
            .unwrap();
        let entry = mem.get("retry").await.unwrap().unwrap();
        mem.swap_embedder(Arc::new(EmptyEmbedding));

        assert_eq!(mem.reindex().await.unwrap(), 0);
        let mut diagnostic = None;
        while let Ok(event) = events.try_recv() {
            if event["attributes"]["error_key"] == "memory.reindex_embedding_failed"
                && event["attributes"]["memory_id"] == entry.id
            {
                diagnostic = Some(event);
                break;
            }
        }
        let diagnostic =
            diagnostic.expect("reindex must report a skipped empty embedding response");
        assert_eq!(diagnostic["severity_text"], "WARN");
        assert_eq!(
            mem.get("retry").await.unwrap().unwrap().content,
            entry.content
        );

        mem.swap_embedder(Arc::new(FixedEmbedding(4)));
        assert_eq!(mem.reindex().await.unwrap(), 1);
        assert_eq!(mem.reindex().await.unwrap(), 0);
    }

    const OLD_TEXT: &str = "orbital draft";

    #[derive(Default)]
    struct PausedKeyedEmbedding {
        started: tokio::sync::Notify,
        resume: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl EmbeddingProvider for PausedKeyedEmbedding {
        fn name(&self) -> &str {
            KeyedEmbedding.name()
        }
        fn dimensions(&self) -> usize {
            KeyedEmbedding.dimensions()
        }
        async fn embed(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
            if texts.contains(&OLD_TEXT) {
                self.started.notify_one();
                self.resume.notified().await;
            }
            KeyedEmbedding.embed(texts).await
        }
    }

    #[tokio::test]
    async fn quota_is_rechecked_after_embedding_across_sqlite_connections() {
        for (namespace, category, expected) in
            [(1, 0, "namespace"), (0, 1, "category"), (2, 0, "namespace")]
        {
            let (tmp, db) = temp_sqlite_keyed();
            let other = SqliteMemory::new("test", tmp.path()).unwrap();
            let paused = Arc::new(PausedKeyedEmbedding::default());
            db.swap_embedder(paused.clone());
            let policy = zeroclaw_config::schema::MemoryPolicyConfig {
                max_entries_per_namespace: namespace,
                max_entries_per_category: category,
                ..Default::default()
            };
            let slow = crate::ScannedMemory::new(db, &policy);
            let fast = crate::ScannedMemory::new(other, &policy);
            let agent = slow.ensure_agent_uuid("default").await.unwrap();
            let left = |key| {
                fast.store_with_metadata(
                    key,
                    "entry",
                    MemoryCategory::Core,
                    None,
                    Some("left"),
                    None,
                )
            };
            // With two slots the original update passes preflight. While it is
            // embedding, move its key away and fill both slots with other keys.
            let moving = namespace == 2;
            if moving {
                left("a").await.unwrap();
            }
            let first = slow.store_with_agent(
                "a",
                OLD_TEXT,
                MemoryCategory::Core,
                None,
                Some("left"),
                None,
                Some(&agent),
            );
            let second = async {
                paused.started.notified().await;
                if moving {
                    fast.store("a", "moved", MemoryCategory::Daily, None)
                        .await
                        .unwrap();
                    left("c").await.unwrap();
                }
                left("b").await.unwrap();
                paused.resume.notify_one();
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(first, second)
            })
            .await
            .expect("embedding must not hold the writer lock");
            let limit = namespace.max(category);
            assert_eq!(
                result.unwrap_err().to_string(),
                format!(
                    "memory write denied by policy: {expected} quota exceeded: {limit}/{limit} entries"
                )
            );
            assert_eq!(
                slow.count_in_scope(Some("left"), Some(&MemoryCategory::Core))
                    .await
                    .unwrap(),
                limit as u64
            );
            let original = slow.get("a").await.unwrap();
            if moving {
                let entry = original.unwrap();
                assert_eq!(entry.namespace, "default");
                assert_eq!(entry.content, "moved");
            } else {
                assert!(original.is_none());
            }
        }
    }

    #[tokio::test]
    async fn private_store_counts_the_principals_namespace() {
        let (_tmp, db) = temp_sqlite();
        let policy = zeroclaw_config::schema::MemoryPolicyConfig {
            max_entries_per_namespace: 1,
            ..Default::default()
        };
        let mem = crate::ScannedMemory::new(db, &policy);
        let scope = PrincipalScope::new("test-principal").with_namespace(Some("left".into()));
        mem.store("default-key", "shared", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store_for_principal(&scope, "one", "first", MemoryCategory::Core, None)
            .await
            .unwrap();
        let err = mem
            .store_for_principal(&scope, "two", "second", MemoryCategory::Core, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("namespace quota exceeded"));
        assert_eq!(mem.count_in_scope(Some("left"), None).await.unwrap(), 1);
    }

    async fn reindex_during_write(
        mem: &SqliteMemory,
        write: impl Future<Output = anyhow::Result<()>>,
    ) -> usize {
        let embedder = Arc::new(PausedKeyedEmbedding::default());
        mem.swap_embedder(embedder.clone());
        let concurrent_write = async {
            embedder.started.notified().await;
            write.await.unwrap();
            embedder.resume.notify_one();
        };
        let (repaired, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(mem.reindex(), concurrent_write)
        })
        .await
        .expect("the write must finish while repair inference is paused");
        repaired.unwrap()
    }

    #[tokio::test]
    async fn reindex_preserves_concurrent_edit_and_repairs_unchanged_row() {
        let (tmp, mem) = temp_sqlite(); // Noop embedder: both rows start without vectors.
        mem.store("note", OLD_TEXT, MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("control", "garden path", MemoryCategory::Core, None)
            .await
            .unwrap();
        let id = mem.get("note").await.unwrap().unwrap().id;

        let repaired = reindex_during_write(
            &mem,
            mem.store("note", "oak grove", MemoryCategory::Core, None),
        )
        .await;
        drop(mem);

        let reopened = SqliteMemory::with_embedder(
            "test",
            tmp.path(),
            Arc::new(KeyedEmbedding),
            1.0,
            0.0,
            1000,
            None,
            SearchMode::Embedding,
        )
        .unwrap();
        let note = reopened.get("note").await.unwrap().unwrap();
        assert_eq!(note.id, id);
        assert_eq!(note.content, "oak grove");
        // Probe the two orthogonal axes without keyword matches. The untouched
        // control must now have a vector, and neither row should hit the old axis.
        let current = reopened
            .recall("woodland", 10, None, None, None)
            .await
            .unwrap();
        assert!(current.iter().any(|entry| entry.key == "control"));
        assert!(current.iter().any(|entry| entry.id == id));
        assert!(
            reopened
                .recall("orbital probe", 10, None, None, None)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(repaired, 1, "only the untouched control was repaired");
    }

    #[tokio::test]
    async fn reindex_skips_changed_text_even_if_embedding_is_still_null() {
        let (tmp, mem) = temp_sqlite();
        mem.store("note", OLD_TEXT, MemoryCategory::Core, None)
            .await
            .unwrap();
        let noop_writer = SqliteMemory::new("test", tmp.path()).unwrap();
        let repaired = reindex_during_write(
            &mem,
            noop_writer.store("note", "oak grove", MemoryCategory::Core, None),
        )
        .await;
        assert_eq!(repaired, 0);
        assert_eq!(
            count_scalar(
                &mem,
                "SELECT COUNT(*) FROM memories WHERE embedding IS NULL"
            ),
            1
        );
    }

    #[tokio::test]
    async fn reindex_skips_already_filled_row_even_if_text_is_unchanged() {
        let (tmp, mem) = temp_sqlite();
        mem.store("note", OLD_TEXT, MemoryCategory::Core, None)
            .await
            .unwrap();
        let writer = SqliteMemory::new("test", tmp.path()).unwrap();
        writer.swap_embedder(Arc::new(KeyedEmbedding));
        let repaired = reindex_during_write(
            &mem,
            writer.store("note", OLD_TEXT, MemoryCategory::Core, None),
        )
        .await;
        assert_eq!(repaired, 0);
    }

    // ── Embedding identity primitives──────────────

    /// Embedder that returns a fixed vector, so store() persists real
    /// (non-NULL) embeddings and populates the embedding cache.
    struct FixedEmbedding(usize);

    #[async_trait::async_trait]
    impl zeroclaw_api::embedding::EmbeddingProvider for FixedEmbedding {
        fn name(&self) -> &str {
            "fixed"
        }
        fn dimensions(&self) -> usize {
            self.0
        }
        async fn embed(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
            Ok(texts.iter().map(|_| vec![0.5f32; self.0]).collect())
        }
    }

    fn identity(
        provider: &str,
        model: &str,
        dimensions: usize,
    ) -> zeroclaw_api::embedding::EmbeddingIdentity {
        zeroclaw_api::embedding::EmbeddingIdentity {
            provider: provider.into(),
            model: model.into(),
            dimensions,
        }
    }

    fn count_scalar(mem: &SqliteMemory, sql: &str) -> i64 {
        let conn = mem.connection().lock();
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    #[test]
    fn embedding_identity_roundtrip() {
        let (_tmp, mem) = temp_sqlite();
        // A fresh store (and any store predating identity tracking) has none.
        assert_eq!(mem.stored_embedding_identity().unwrap(), None);

        let id = identity("openai", "text-embedding-3-small", 1536);
        mem.record_embedding_identity(&id).unwrap();
        assert_eq!(mem.stored_embedding_identity().unwrap(), Some(id));
    }

    #[test]
    fn embedding_identity_partial_rows_read_as_absent() {
        let (_tmp, mem) = temp_sqlite();
        {
            let conn = mem.connection().lock();
            conn.execute(
                "INSERT INTO memory_meta (key, value) VALUES ('embedding_model', 'orphan')",
                [],
            )
            .unwrap();
        }
        assert_eq!(mem.stored_embedding_identity().unwrap(), None);
    }

    #[tokio::test]
    async fn invalidate_nulls_vectors_clears_cache_and_stamps_identity() {
        let tmp = TempDir::new().unwrap();
        let mem = SqliteMemory::with_embedder(
            "test",
            tmp.path(),
            Arc::new(FixedEmbedding(4)),
            0.7,
            0.3,
            1000,
            None,
            SearchMode::default(),
        )
        .unwrap();
        mem.record_embedding_identity(&identity("openai", "old-model", 4))
            .unwrap();

        mem.store("a", "alpha content", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("b", "beta content", MemoryCategory::Core, None)
            .await
            .unwrap();
        assert_eq!(
            count_scalar(
                &mem,
                "SELECT COUNT(*) FROM memories WHERE embedding IS NOT NULL"
            ),
            2
        );
        assert_eq!(
            count_scalar(&mem, "SELECT COUNT(*) FROM embedding_cache"),
            2
        );

        let new_id = identity("openai", "new-model", 4);
        let invalidated = mem
            .invalidate_embeddings_for_identity_change(&new_id)
            .unwrap();

        assert_eq!(invalidated, 2);
        assert_eq!(
            count_scalar(
                &mem,
                "SELECT COUNT(*) FROM memories WHERE embedding IS NOT NULL"
            ),
            0
        );
        assert_eq!(
            count_scalar(&mem, "SELECT COUNT(*) FROM embedding_cache"),
            0
        );
        assert_eq!(mem.stored_embedding_identity().unwrap(), Some(new_id));

        // Content is retained, so the existing reindex path re-embeds losslessly.
        let reembedded = mem.reindex().await.unwrap();
        assert_eq!(reembedded, 2);
        assert_eq!(
            count_scalar(
                &mem,
                "SELECT COUNT(*) FROM memories WHERE embedding IS NOT NULL"
            ),
            2
        );
    }

    // ── Recall limit test ────────────────────────────────────────

    #[tokio::test]
    async fn recall_respects_limit() {
        let (_tmp, mem) = temp_sqlite();
        for i in 0..20 {
            mem.store(
                &format!("k{i}"),
                &format!("common keyword item {i}"),
                MemoryCategory::Core,
                None,
            )
            .await
            .unwrap();
        }

        let results = mem
            .recall("common keyword", 5, None, None, None)
            .await
            .unwrap();
        assert!(results.len() <= 5);
    }

    // ── Score presence test ──────────────────────────────────────

    #[tokio::test]
    async fn recall_results_have_scores() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("s1", "scored result test", MemoryCategory::Core, None)
            .await
            .unwrap();

        let results = mem.recall("scored", 10, None, None, None).await.unwrap();
        assert!(!results.is_empty());
        for r in &results {
            assert!(r.score.is_some(), "Expected score on result: {:?}", r.key);
        }
    }

    // ── Edge cases: FTS5 special characters ──────────────────────

    #[tokio::test]
    async fn recall_with_quotes_in_query() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("q1", "He said hello world", MemoryCategory::Core, None)
            .await
            .unwrap();
        // Quotes in query should not crash FTS5
        let results = mem.recall("\"hello\"", 10, None, None, None).await.unwrap();
        // May or may not match depending on FTS5 escaping, but must not error
        assert!(results.len() <= 10);
    }

    #[tokio::test]
    async fn recall_with_asterisk_in_query() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("a1", "wildcard test content", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("b1", "unrelated recent content", MemoryCategory::Core, None)
            .await
            .unwrap();
        let results = mem.recall("wild*", 10, None, None, None).await.unwrap();
        assert!(results.iter().any(|entry| entry.key == "a1"));
        assert!(results.iter().all(|entry| entry.key != "b1"));
    }

    #[tokio::test]
    async fn recall_prefix_wildcard_like_fallback_keeps_token_prefix() {
        let tmp = TempDir::new().unwrap();
        let mem = SqliteMemory::with_embedder(
            "test",
            tmp.path(),
            Arc::new(zeroclaw_providers::embedding::NoopEmbedding),
            0.7,
            0.3,
            1000,
            None,
            SearchMode::Embedding,
        )
        .unwrap();
        mem.store("a1", "fallback wildcard token", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("b1", "fallback unwild token", MemoryCategory::Core, None)
            .await
            .unwrap();

        let results = mem.recall("wild*", 10, None, None, None).await.unwrap();
        assert!(results.iter().any(|entry| entry.key == "a1"));
        assert!(results.iter().all(|entry| entry.key != "b1"));
    }

    #[tokio::test]
    async fn recall_prefix_wildcard_like_fallback_overfetches_filtered_rows() {
        let tmp = TempDir::new().unwrap();
        let mem = SqliteMemory::with_embedder(
            "test",
            tmp.path(),
            Arc::new(zeroclaw_providers::embedding::NoopEmbedding),
            0.7,
            0.3,
            1000,
            None,
            SearchMode::Embedding,
        )
        .unwrap();
        mem.store(
            "real",
            "fallback wildcard token",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();
        for i in 0..3 {
            mem.store(
                &format!("noise{i}"),
                "fallback unwild token",
                MemoryCategory::Core,
                None,
            )
            .await
            .unwrap();
        }
        {
            let conn = mem.conn.lock();
            conn.execute(
                "UPDATE memories SET updated_at = ?1 WHERE key = ?2",
                rusqlite::params!["2026-05-03T00:00:00Z", "real"],
            )
            .unwrap();
            for i in 0..3 {
                conn.execute(
                    "UPDATE memories SET updated_at = ?1 WHERE key = ?2",
                    rusqlite::params![format!("2026-05-03T00:00:0{}Z", i + 1), format!("noise{i}")],
                )
                .unwrap();
            }
        }

        let results = mem.recall("wild*", 1, None, None, None).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].key, "real");
    }

    #[tokio::test]
    async fn recall_with_parentheses_in_query() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("p1", "function call test", MemoryCategory::Core, None)
            .await
            .unwrap();
        let results = mem
            .recall("function()", 10, None, None, None)
            .await
            .unwrap();
        assert!(results.len() <= 10);
    }

    #[tokio::test]
    async fn recall_with_sql_injection_attempt() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("safe", "normal content", MemoryCategory::Core, None)
            .await
            .unwrap();
        // Should not crash or leak data
        let results = mem
            .recall("'; DROP TABLE memories; --", 10, None, None, None)
            .await
            .unwrap();
        assert!(results.len() <= 10);
        // Table should still exist
        assert_eq!(mem.count().await.unwrap(), 1);
    }

    // ── Edge cases: store ────────────────────────────────────────

    #[tokio::test]
    async fn store_empty_content() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("empty", "", MemoryCategory::Core, None)
            .await
            .unwrap();
        let entry = mem.get("empty").await.unwrap().unwrap();
        assert_eq!(entry.content, "");
    }

    #[tokio::test]
    async fn store_empty_key() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("", "content for empty key", MemoryCategory::Core, None)
            .await
            .unwrap();
        let entry = mem.get("").await.unwrap().unwrap();
        assert_eq!(entry.content, "content for empty key");
    }

    #[tokio::test]
    async fn store_very_long_content() {
        let (_tmp, mem) = temp_sqlite();
        let long_content = "x".repeat(100_000);
        mem.store("long", &long_content, MemoryCategory::Core, None)
            .await
            .unwrap();
        let entry = mem.get("long").await.unwrap().unwrap();
        assert_eq!(entry.content.len(), 100_000);
    }

    #[tokio::test]
    async fn store_unicode_and_emoji() {
        let (_tmp, mem) = temp_sqlite();
        mem.store(
            "emoji_key_🦀",
            "こんにちは 🚀 Ñoño",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();
        let entry = mem.get("emoji_key_🦀").await.unwrap().unwrap();
        assert_eq!(entry.content, "こんにちは 🚀 Ñoño");
    }

    #[tokio::test]
    async fn store_content_with_newlines_and_tabs() {
        let (_tmp, mem) = temp_sqlite();
        let content = "line1\nline2\ttab\rcarriage\n\nnewparagraph";
        mem.store("whitespace", content, MemoryCategory::Core, None)
            .await
            .unwrap();
        let entry = mem.get("whitespace").await.unwrap().unwrap();
        assert_eq!(entry.content, content);
    }

    // ── Edge cases: recall ───────────────────────────────────────

    #[tokio::test]
    async fn recall_single_character_query() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("a", "x marks the spot", MemoryCategory::Core, None)
            .await
            .unwrap();
        // Single char may not match FTS5 but LIKE fallback should work
        let results = mem.recall("x", 10, None, None, None).await.unwrap();
        // Should not crash; may or may not find results
        assert!(results.len() <= 10);
    }

    #[tokio::test]
    async fn recall_limit_zero() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("a", "some content", MemoryCategory::Core, None)
            .await
            .unwrap();
        let results = mem.recall("some", 0, None, None, None).await.unwrap();
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn recall_limit_one() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("a", "matching content alpha", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("b", "matching content beta", MemoryCategory::Core, None)
            .await
            .unwrap();
        let results = mem
            .recall("matching content", 1, None, None, None)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
    }

    #[tokio::test]
    async fn recall_matches_by_key_not_just_content() {
        let (_tmp, mem) = temp_sqlite();
        mem.store(
            "rust_preferences",
            "User likes systems programming",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();
        // "rust" appears in key but not content — LIKE fallback checks key too
        let results = mem.recall("rust", 10, None, None, None).await.unwrap();
        assert!(!results.is_empty(), "Should match by key");
    }

    #[tokio::test]
    async fn recall_unicode_query() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("jp", "日本語のテスト", MemoryCategory::Core, None)
            .await
            .unwrap();
        let results = mem.recall("日本語", 10, None, None, None).await.unwrap();
        assert!(!results.is_empty());
    }

    // ── Edge cases: schema idempotency ───────────────────────────

    #[tokio::test]
    async fn schema_idempotent_reopen() {
        let tmp = TempDir::new().unwrap();
        {
            let mem = SqliteMemory::new("test", tmp.path()).unwrap();
            mem.store("k1", "v1", MemoryCategory::Core, None)
                .await
                .unwrap();
        }
        // Open again — init_schema runs again on existing DB
        let mem2 = SqliteMemory::new("test", tmp.path()).unwrap();
        let entry = mem2.get("k1").await.unwrap();
        assert!(entry.is_some());
        assert_eq!(entry.unwrap().content, "v1");
        // Store more data — should work fine
        mem2.store("k2", "v2", MemoryCategory::Daily, None)
            .await
            .unwrap();
        assert_eq!(mem2.count().await.unwrap(), 2);
    }

    #[tokio::test]
    async fn schema_triple_open() {
        let tmp = TempDir::new().unwrap();
        let _m1 = SqliteMemory::new("test", tmp.path()).unwrap();
        let _m2 = SqliteMemory::new("test", tmp.path()).unwrap();
        let m3 = SqliteMemory::new("test", tmp.path()).unwrap();
        assert!(m3.health_check().await);
    }

    // ── Edge cases: forget + FTS5 consistency ────────────────────

    #[tokio::test]
    async fn forget_then_recall_no_ghost_results() {
        let (_tmp, mem) = temp_sqlite();
        mem.store(
            "ghost",
            "phantom memory content",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();
        mem.forget("ghost").await.unwrap();
        let results = mem
            .recall("phantom memory", 10, None, None, None)
            .await
            .unwrap();
        assert!(
            results.is_empty(),
            "Deleted memory should not appear in recall"
        );
    }

    #[tokio::test]
    async fn forget_and_re_store_same_key() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("cycle", "version 1", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.forget("cycle").await.unwrap();
        mem.store("cycle", "version 2", MemoryCategory::Core, None)
            .await
            .unwrap();
        let entry = mem.get("cycle").await.unwrap().unwrap();
        assert_eq!(entry.content, "version 2");
        assert_eq!(mem.count().await.unwrap(), 1);
    }

    // ── Edge cases: reindex ──────────────────────────────────────

    #[tokio::test]
    async fn reindex_empty_db() {
        let (_tmp, mem) = temp_sqlite();
        let count = mem.reindex().await.unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn reindex_twice_is_safe() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("r1", "reindex data", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.reindex().await.unwrap();
        let count = mem.reindex().await.unwrap();
        assert_eq!(count, 0); // Noop embedder → nothing to re-embed
        // Data should still be intact
        let results = mem.recall("reindex", 10, None, None, None).await.unwrap();
        assert_eq!(results.len(), 1);
    }

    // ── Edge cases: content_hash ─────────────────────────────────

    #[test]
    fn content_hash_empty_string() {
        let h = SqliteMemory::content_hash("");
        assert!(!h.is_empty());
        assert_eq!(h.len(), 16); // 16 hex chars
    }

    #[test]
    fn content_hash_unicode() {
        let h1 = SqliteMemory::content_hash("🦀");
        let h2 = SqliteMemory::content_hash("🦀");
        assert_eq!(h1, h2);
        let h3 = SqliteMemory::content_hash("🚀");
        assert_ne!(h1, h3);
    }

    #[test]
    fn content_hash_long_input() {
        let long = "a".repeat(1_000_000);
        let h = SqliteMemory::content_hash(&long);
        assert_eq!(h.len(), 16);
    }

    // ── Edge cases: category helpers ─────────────────────────────

    #[test]
    fn category_roundtrip_custom_with_spaces() {
        let cat = MemoryCategory::Custom("my custom category".into());
        let s = SqliteMemory::category_to_str(&cat);
        assert_eq!(s, "my custom category");
        let back = SqliteMemory::str_to_category(&s);
        assert_eq!(back, cat);
    }

    #[test]
    fn category_roundtrip_empty_custom() {
        let cat = MemoryCategory::Custom(String::new());
        let s = SqliteMemory::category_to_str(&cat);
        assert_eq!(s, "");
        let back = SqliteMemory::str_to_category(&s);
        assert_eq!(back, MemoryCategory::Custom(String::new()));
    }

    // ── Edge cases: list ─────────────────────────────────────────

    #[tokio::test]
    async fn list_custom_category() {
        let (_tmp, mem) = temp_sqlite();
        mem.store(
            "c1",
            "custom1",
            MemoryCategory::Custom("project".into()),
            None,
        )
        .await
        .unwrap();
        mem.store(
            "c2",
            "custom2",
            MemoryCategory::Custom("project".into()),
            None,
        )
        .await
        .unwrap();
        mem.store("c3", "other", MemoryCategory::Core, None)
            .await
            .unwrap();

        let project = mem
            .list(Some(&MemoryCategory::Custom("project".into())), None)
            .await
            .unwrap();
        assert_eq!(project.len(), 2);
    }

    #[tokio::test]
    async fn list_empty_db() {
        let (_tmp, mem) = temp_sqlite();
        let all = mem.list(None, None).await.unwrap();
        assert!(all.is_empty());
    }

    // ── Bulk deletion tests ───────────────────────────────────────

    #[tokio::test]
    async fn store_preserving_provenance_never_transfers_a_claimed_row() {
        let (_tmp, mem) = temp_sqlite();
        assert!(
            mem.store_preserving_provenance(
                "discord_1",
                "owner content",
                MemoryCategory::Custom("discord".into()),
                Some("channel-1"),
                "discord.owner",
            )
            .await
            .unwrap()
        );

        // A different namespace and a different channel are both foreign
        // provenance; neither may take the key.
        for (namespace, session) in [
            ("discord.observer", Some("channel-1")),
            ("discord.owner", Some("channel-2")),
            ("discord.owner", None),
        ] {
            assert!(
                !mem.store_preserving_provenance(
                    "discord_1",
                    "foreign content",
                    MemoryCategory::Custom("discord".into()),
                    session,
                    namespace,
                )
                .await
                .unwrap()
            );
        }

        let entry = mem.get("discord_1").await.unwrap().unwrap();
        assert_eq!(entry.content, "owner content");
        assert_eq!(entry.namespace, "discord.owner");
        assert_eq!(entry.session_id.as_deref(), Some("channel-1"));

        // Scoped search visibility follows the preserved namespace.
        let owned = mem
            .recall_in_namespaces(&["discord.owner".to_string()], "*", 10, None, None, None)
            .await
            .unwrap();
        assert_eq!(owned.len(), 1);
        assert_eq!(owned[0].key, "discord_1");
        assert!(
            mem.recall_in_namespaces(&["discord.observer".to_string()], "*", 10, None, None, None)
                .await
                .unwrap()
                .is_empty()
        );

        // Redelivery to the owning provenance is still an ordinary refresh.
        assert!(
            mem.store_preserving_provenance(
                "discord_1",
                "owner content (refreshed)",
                MemoryCategory::Custom("discord".into()),
                Some("channel-1"),
                "discord.owner",
            )
            .await
            .unwrap()
        );
        assert_eq!(
            mem.get("discord_1").await.unwrap().unwrap().content,
            "owner content (refreshed)"
        );
    }

    #[tokio::test]
    async fn provenance_conditional_update_and_delete_fail_closed() {
        let (_tmp, mem) = temp_sqlite();
        mem.store_with_metadata(
            "discord_1",
            "original",
            MemoryCategory::Custom("discord".into()),
            Some("channel-1"),
            Some("discord.owner"),
            None,
        )
        .await
        .unwrap();
        let entry = mem.get("discord_1").await.unwrap().unwrap();

        assert!(
            !mem.update_content_if_provenance(
                "discord_1",
                "foreign update",
                "discord.observer",
                Some("channel-1"),
                entry.agent_id.as_deref(),
            )
            .await
            .unwrap()
        );
        assert!(
            !mem.forget_if_provenance(
                "discord_1",
                "discord.owner",
                Some("foreign-channel"),
                entry.agent_id.as_deref(),
            )
            .await
            .unwrap()
        );
        assert_eq!(
            mem.get("discord_1").await.unwrap().unwrap().content,
            "original"
        );

        assert!(
            mem.update_content_if_provenance(
                "discord_1",
                "owned update",
                "discord.owner",
                Some("channel-1"),
                entry.agent_id.as_deref(),
            )
            .await
            .unwrap()
        );
        assert_eq!(
            mem.get("discord_1").await.unwrap().unwrap().content,
            "owned update"
        );
        assert!(
            mem.forget_if_provenance(
                "discord_1",
                "discord.owner",
                Some("channel-1"),
                entry.agent_id.as_deref(),
            )
            .await
            .unwrap()
        );
        assert!(mem.get("discord_1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn sqlite_purge_namespace_deletes_only_all_matching_entries() {
        let (_tmp, mem) = temp_sqlite();

        mem.store_with_metadata("a", "data", MemoryCategory::Core, None, Some("ns1"), None)
            .await
            .unwrap();
        mem.store_with_metadata("b", "data", MemoryCategory::Core, None, Some("ns2"), None)
            .await
            .unwrap();

        let in_ns1 =
            |entries: &[MemoryEntry]| entries.iter().filter(|e| e.namespace == "ns1").count();

        let before = mem.list(None, None).await.unwrap();
        let deleted = mem.purge_namespace("ns1").await.unwrap();
        let after = mem.list(None, None).await.unwrap();

        assert_eq!(in_ns1(&after), 0);
        assert_eq!(after.len() - in_ns1(&after), before.len() - in_ns1(&before));
        assert_eq!(deleted, in_ns1(&before));
    }

    #[tokio::test]
    async fn sqlite_purge_session_removes_all_matching_entries() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("a1", "data1", MemoryCategory::Core, Some("sess-a"))
            .await
            .unwrap();
        mem.store("a2", "data2", MemoryCategory::Core, Some("sess-a"))
            .await
            .unwrap();
        mem.store("b1", "data3", MemoryCategory::Core, Some("sess-b"))
            .await
            .unwrap();

        let count = mem.purge_session("sess-a").await.unwrap();
        assert_eq!(count, 2);
        assert_eq!(mem.count().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn sqlite_purge_session_preserves_other_sessions() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("a1", "data1", MemoryCategory::Core, Some("sess-a"))
            .await
            .unwrap();
        mem.store("b1", "data2", MemoryCategory::Core, Some("sess-b"))
            .await
            .unwrap();
        mem.store("c1", "data3", MemoryCategory::Core, None)
            .await
            .unwrap();

        let count = mem.purge_session("sess-a").await.unwrap();
        assert_eq!(count, 1);
        assert_eq!(mem.count().await.unwrap(), 2);

        let remaining = mem.list(None, None).await.unwrap();
        assert!(
            remaining
                .iter()
                .all(|e| e.session_id.as_deref() != Some("sess-a"))
        );
    }

    #[tokio::test]
    async fn sqlite_purge_session_returns_count() {
        let (_tmp, mem) = temp_sqlite();
        for i in 0..3 {
            mem.store(
                &format!("k{i}"),
                "data",
                MemoryCategory::Core,
                Some("target-sess"),
            )
            .await
            .unwrap();
        }

        let count = mem.purge_session("target-sess").await.unwrap();
        assert_eq!(count, 3);
    }

    #[tokio::test]
    async fn sqlite_purge_session_empty_session_is_noop() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("a", "data", MemoryCategory::Core, Some("sess"))
            .await
            .unwrap();

        let count = mem.purge_session("").await.unwrap();
        assert_eq!(count, 0);
        assert_eq!(mem.count().await.unwrap(), 1);
    }

    // ── Session isolation ─────────────────────────────────────────

    #[tokio::test]
    async fn store_and_recall_with_session_id() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("k1", "session A fact", MemoryCategory::Core, Some("sess-a"))
            .await
            .unwrap();
        mem.store("k2", "session B fact", MemoryCategory::Core, Some("sess-b"))
            .await
            .unwrap();
        mem.store("k3", "no session fact", MemoryCategory::Core, None)
            .await
            .unwrap();

        // Recall with session-a filter returns only session-a entry
        let results = mem
            .recall("fact", 10, Some("sess-a"), None, None)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].key, "k1");
        assert_eq!(results[0].session_id.as_deref(), Some("sess-a"));
    }

    #[tokio::test]
    async fn recall_no_session_filter_returns_all() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("k1", "alpha fact", MemoryCategory::Core, Some("sess-a"))
            .await
            .unwrap();
        mem.store("k2", "beta fact", MemoryCategory::Core, Some("sess-b"))
            .await
            .unwrap();
        mem.store("k3", "gamma fact", MemoryCategory::Core, None)
            .await
            .unwrap();

        // Recall without session filter returns all matching entries
        let results = mem.recall("fact", 10, None, None, None).await.unwrap();
        assert_eq!(results.len(), 3);
    }

    #[tokio::test]
    async fn cross_session_recall_isolation() {
        let (_tmp, mem) = temp_sqlite();
        mem.store(
            "secret",
            "session A secret data",
            MemoryCategory::Core,
            Some("sess-a"),
        )
        .await
        .unwrap();

        // Session B cannot see session A data
        let results = mem
            .recall("secret", 10, Some("sess-b"), None, None)
            .await
            .unwrap();
        assert!(results.is_empty());

        // Session A can see its own data
        let results = mem
            .recall("secret", 10, Some("sess-a"), None, None)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
    }

    #[tokio::test]
    async fn list_includes_older_sessions_beyond_the_first_thousand_rows() -> anyhow::Result<()> {
        let (_tmp, mem) = temp_sqlite();
        mem.store("first", "earlier note", MemoryCategory::Core, Some("early"))
            .await?;
        mem.conn.lock().execute(
            "UPDATE memories SET updated_at = '2000-01-01T00:00:00Z' WHERE key = 'first'",
            [],
        )?;
        for i in 0..1_000 {
            mem.store(
                &format!("recent-{i}"),
                "recent note",
                MemoryCategory::Core,
                Some("late"),
            )
            .await?;
        }

        for category in [None, Some(&MemoryCategory::Core)] {
            let early = mem.list(category, Some("early")).await?;
            assert_eq!(early.len(), 1);
            assert_eq!(early[0].key, "first");

            let all = mem.list(category, None).await?;
            assert_eq!(all.len(), 1_001);
            assert_eq!(all[1_000].key, "first");
        }
        assert!(
            mem.list(Some(&MemoryCategory::Daily), Some("early"))
                .await?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn list_with_session_filter() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("k1", "a1", MemoryCategory::Core, Some("sess-a"))
            .await
            .unwrap();
        mem.store("k2", "a2", MemoryCategory::Conversation, Some("sess-a"))
            .await
            .unwrap();
        mem.store("k3", "b1", MemoryCategory::Core, Some("sess-b"))
            .await
            .unwrap();
        mem.store("k4", "none1", MemoryCategory::Core, None)
            .await
            .unwrap();

        // List with session-a filter
        let results = mem.list(None, Some("sess-a")).await.unwrap();
        assert_eq!(results.len(), 2);
        assert!(
            results
                .iter()
                .all(|e| e.session_id.as_deref() == Some("sess-a"))
        );

        // List with session-a + category filter
        let results = mem
            .list(Some(&MemoryCategory::Core), Some("sess-a"))
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].key, "k1");
    }

    #[tokio::test]
    async fn schema_migration_idempotent_on_reopen() {
        let tmp = TempDir::new().unwrap();

        // First open: creates schema + migration
        {
            let mem = SqliteMemory::new("test", tmp.path()).unwrap();
            mem.store("k1", "before reopen", MemoryCategory::Core, Some("sess-x"))
                .await
                .unwrap();
        }

        // Second open: migration runs again but is idempotent
        {
            let mem = SqliteMemory::new("test", tmp.path()).unwrap();
            let results = mem
                .recall("reopen", 10, Some("sess-x"), None, None)
                .await
                .unwrap();
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].key, "k1");
            assert_eq!(results[0].session_id.as_deref(), Some("sess-x"));
        }
    }

    #[tokio::test]
    async fn count_in_scope_counts_only_active_rows() {
        let (_tmp, mem) = temp_sqlite();

        mem.store_with_options(
            "core_alpha",
            "core alpha",
            MemoryCategory::Core,
            None,
            StoreOptions {
                namespace: Some("alpha".to_string()),
                pinned: true,
                ..StoreOptions::default()
            },
        )
        .await
        .unwrap();
        mem.store_with_options(
            "daily_alpha",
            "daily alpha",
            MemoryCategory::Daily,
            None,
            StoreOptions {
                namespace: Some("alpha".to_string()),
                ..StoreOptions::default()
            },
        )
        .await
        .unwrap();
        mem.store_with_options(
            "core_beta",
            "core beta",
            MemoryCategory::Core,
            None,
            StoreOptions {
                namespace: Some("beta".to_string()),
                ..StoreOptions::default()
            },
        )
        .await
        .unwrap();

        let beta = mem
            .get("core_beta")
            .await
            .unwrap()
            .expect("core_beta should exist before supersede");
        mem.supersede(&[beta.id], "core_alpha").await.unwrap();

        assert_eq!(mem.count_in_scope(Some("alpha"), None).await.unwrap(), 2);
        assert_eq!(mem.count_in_scope(Some("beta"), None).await.unwrap(), 0);
        assert_eq!(
            mem.count_in_scope(None, Some(&MemoryCategory::Core))
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            mem.count_in_scope(None, Some(&MemoryCategory::Daily))
                .await
                .unwrap(),
            1
        );
        assert_eq!(mem.count_in_scope(None, None).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn stats_reports_memory_store_telemetry() {
        let (_tmp, mem) = temp_sqlite();

        mem.store_with_options(
            "core_alpha",
            "core alpha 界🦀",
            MemoryCategory::Core,
            None,
            StoreOptions {
                pinned: true,
                ..StoreOptions::default()
            },
        )
        .await
        .unwrap();
        mem.store("daily_alpha", "daily alpha", MemoryCategory::Daily, None)
            .await
            .unwrap();
        mem.store("core_beta", "core beta", MemoryCategory::Core, None)
            .await
            .unwrap();

        let beta = mem
            .get("core_beta")
            .await
            .unwrap()
            .expect("core_beta should exist before supersede");
        mem.supersede(&[beta.id], "core_alpha").await.unwrap();

        let stats = mem.stats().await.unwrap();
        assert_eq!(stats.total_rows, 3);
        assert_eq!(stats.superseded_rows, 1);
        assert_eq!(stats.pinned_rows, 1);
        assert_eq!(
            stats.bytes,
            "core alpha 界🦀".len() as u64 + "daily alpha".len() as u64 + "core beta".len() as u64
        );

        let by_category: std::collections::HashMap<_, _> = stats.by_category.into_iter().collect();
        assert_eq!(by_category.get("core"), Some(&2));
        assert_eq!(by_category.get("daily"), Some(&1));
    }

    #[tokio::test]
    async fn store_with_options_round_trips_memory_kind() {
        let (_tmp, mem) = temp_sqlite();

        mem.store_with_options(
            "decision",
            "Use staged rollout",
            MemoryCategory::Core,
            None,
            StoreOptions::default().with_kind(super::super::traits::MemoryKind::Semantic(
                super::super::traits::SemanticSubtype::Decision,
            )),
        )
        .await
        .unwrap();

        let entry = mem
            .get("decision")
            .await
            .unwrap()
            .expect("kind-tagged row should be readable");
        assert_eq!(
            entry.kind,
            Some(super::super::traits::MemoryKind::Semantic(
                super::super::traits::SemanticSubtype::Decision
            ))
        );

        let recalled = mem.recall("rollout", 5, None, None, None).await.unwrap();
        assert_eq!(
            recalled.first().and_then(|entry| entry.kind.clone()),
            Some(super::super::traits::MemoryKind::Semantic(
                super::super::traits::SemanticSubtype::Decision
            ))
        );
    }

    #[tokio::test]
    async fn pinned_round_trips_through_get_list_recall_and_export() {
        let (_tmp, mem) = temp_sqlite();

        mem.store_with_options(
            "pinned_readback",
            "pinned readback marker",
            MemoryCategory::Core,
            Some("session-pinned"),
            StoreOptions {
                pinned: true,
                ..StoreOptions::default()
            },
        )
        .await
        .unwrap();

        let entry = mem
            .get("pinned_readback")
            .await
            .unwrap()
            .expect("pinned row should be readable");
        assert!(entry.pinned);

        let listed = mem
            .list(Some(&MemoryCategory::Core), Some("session-pinned"))
            .await
            .unwrap();
        assert!(
            listed
                .iter()
                .any(|entry| entry.key == "pinned_readback" && entry.pinned)
        );

        let recalled = mem
            .recall("readback", 10, Some("session-pinned"), None, None)
            .await
            .unwrap();
        assert!(
            recalled
                .iter()
                .any(|entry| entry.key == "pinned_readback" && entry.pinned)
        );

        let exported = mem.export(&ExportFilter::default()).await.unwrap();
        assert!(
            exported
                .iter()
                .any(|entry| entry.key == "pinned_readback" && entry.pinned)
        );
    }

    #[tokio::test]
    async fn tenant_id_round_trips_through_get_list_recall_and_export() {
        let (_tmp, mem) = temp_sqlite();

        mem.store_with_options(
            "tenant_scoped",
            "tenant scoped marker",
            MemoryCategory::Core,
            Some("session-tenant"),
            StoreOptions::default().with_tenant_id("acme"),
        )
        .await
        .unwrap();

        let entry = mem
            .get("tenant_scoped")
            .await
            .unwrap()
            .expect("tenant-scoped row should be readable");
        assert_eq!(entry.tenant_id.as_deref(), Some("acme"));

        let listed = mem
            .list(Some(&MemoryCategory::Core), Some("session-tenant"))
            .await
            .unwrap();
        assert!(listed.iter().any(
            |entry| entry.key == "tenant_scoped" && entry.tenant_id.as_deref() == Some("acme")
        ));

        let recalled = mem
            .recall("marker", 10, Some("session-tenant"), None, None)
            .await
            .unwrap();
        assert!(recalled.iter().any(
            |entry| entry.key == "tenant_scoped" && entry.tenant_id.as_deref() == Some("acme")
        ));

        let exported = mem.export(&ExportFilter::default()).await.unwrap();
        assert!(exported.iter().any(
            |entry| entry.key == "tenant_scoped" && entry.tenant_id.as_deref() == Some("acme")
        ));
    }

    #[tokio::test]
    async fn retired_keys_reject_writes_without_losing_history() -> anyhow::Result<()> {
        use MemoryCategory::Core;
        let (tmp, mem) = temp_sqlite();
        mem.store("old", "amber gate", Core, None).await?;
        mem.store("new", "cobalt gate", Core, None).await?;
        let old = mem.get("old").await?.unwrap();
        let new = mem.get("new").await?.unwrap();
        mem.supersede(std::slice::from_ref(&old.id), &new.id)
            .await?;
        let err = mem
            .store("old", "violet gate", Core, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("superseded"));
        assert_eq!(mem.get("old").await?.unwrap().content, old.content);
        drop(mem);

        let reopened = SqliteMemory::new("test", tmp.path())?;
        let history = reopened.get("old").await?.unwrap();
        assert_eq!(history.id, old.id);
        assert_eq!(history.content, old.content);
        assert_eq!(history.superseded_by.as_deref(), Some(new.id.as_str()));
        let hits = reopened.recall("gate", 10, None, None, None).await?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, new.id);
        Ok(())
    }

    #[tokio::test]
    async fn supersede_soft_hides_losers_but_keeps_them_reversible() {
        let (_tmp, mem) = temp_sqlite();

        mem.store_with_options(
            "old_fact",
            "the office is in Denver",
            MemoryCategory::Core,
            Some("s"),
            StoreOptions::default(),
        )
        .await
        .unwrap();
        mem.store_with_options(
            "new_fact",
            "the office moved to Austin",
            MemoryCategory::Core,
            Some("s"),
            StoreOptions::default(),
        )
        .await
        .unwrap();

        let old = mem.get("old_fact").await.unwrap().expect("old row present");
        let new = mem.get("new_fact").await.unwrap().expect("new row present");

        mem.supersede(std::slice::from_ref(&old.id), &new.id)
            .await
            .unwrap();

        // Recall hides the superseded loser but still surfaces the winner.
        let recalled = mem
            .recall("office", 10, Some("s"), None, None)
            .await
            .unwrap();
        assert!(
            recalled.iter().all(|e| e.key != "old_fact"),
            "superseded row must not surface in recall"
        );
        assert!(
            recalled.iter().any(|e| e.key == "new_fact"),
            "the superseding row still recalls"
        );

        // Soft-hide, not hard delete: the row persists with a supersede marker.
        let hidden = mem
            .get("old_fact")
            .await
            .unwrap()
            .expect("supersede is reversible, the row still exists");
        assert_eq!(
            hidden.superseded_by.as_deref(),
            Some(new.id.as_str()),
            "the loser records who superseded it"
        );
    }

    #[tokio::test]
    async fn schema_migration_tolerates_concurrent_initialization() {
        let tmp = TempDir::new().unwrap();

        // Seed an "old" DB that is missing the newer columns, so migrations have
        // real work to do when multiple initializers race.
        let db_path = tmp.path().join("memory").join("brain.db");
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS memories (
                    id          TEXT PRIMARY KEY,
                    key         TEXT NOT NULL UNIQUE,
                    content     TEXT NOT NULL,
                    category    TEXT NOT NULL DEFAULT 'core',
                    embedding   BLOB,
                    created_at  TEXT NOT NULL,
                    updated_at  TEXT NOT NULL
                );",
            )
            .unwrap();
        }

        let workers = 12usize;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(workers));
        let mut handles = Vec::new();
        for _ in 0..workers {
            let dir = tmp.path().to_path_buf();
            let barrier = barrier.clone();
            handles.push(tokio::task::spawn_blocking(move || {
                barrier.wait();
                SqliteMemory::new("test", &dir)
            }));
        }

        for h in handles {
            h.await.unwrap().unwrap();
        }

        // Ensure all expected columns exist after the concurrent migration.
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let mut stmt = conn.prepare("PRAGMA table_info(memories)").unwrap();
        let mut rows = stmt.query([]).unwrap();
        let mut cols = std::collections::HashSet::<String>::new();
        while let Some(row) = rows.next().unwrap() {
            cols.insert(row.get::<_, String>(1).unwrap());
        }

        assert!(cols.contains("session_id"));
        assert!(cols.contains("namespace"));
        assert!(cols.contains("importance"));
        assert!(cols.contains("superseded_by"));
    }

    // ── §4.1 Concurrent write contention tests ──────────────

    #[tokio::test]
    async fn sqlite_concurrent_writes_no_data_loss() {
        let (_tmp, mem) = temp_sqlite();
        let mem = std::sync::Arc::new(mem);

        let mut handles = Vec::new();
        for i in 0..10 {
            let mem = std::sync::Arc::clone(&mem);
            handles.push(zeroclaw_spawn::spawn!(async move {
                mem.store(
                    &format!("concurrent_key_{i}"),
                    &format!("value_{i}"),
                    MemoryCategory::Core,
                    None,
                )
                .await
                .unwrap();
            }));
        }

        for handle in handles {
            handle.await.unwrap();
        }

        let count = mem.count().await.unwrap();
        assert_eq!(
            count, 10,
            "all 10 concurrent writes must succeed without data loss"
        );
    }

    #[tokio::test]
    async fn sqlite_concurrent_read_write_no_panic() {
        let (_tmp, mem) = temp_sqlite();
        let mem = std::sync::Arc::new(mem);

        // Pre-populate
        mem.store("shared_key", "initial", MemoryCategory::Core, None)
            .await
            .unwrap();

        let mut handles = Vec::new();

        // Concurrent reads
        for _ in 0..5 {
            let mem = std::sync::Arc::clone(&mem);
            handles.push(zeroclaw_spawn::spawn!(async move {
                let _ = mem.get("shared_key").await.unwrap();
            }));
        }

        // Concurrent writes
        for i in 0..5 {
            let mem = std::sync::Arc::clone(&mem);
            handles.push(zeroclaw_spawn::spawn!(async move {
                mem.store(
                    &format!("key_{i}"),
                    &format!("val_{i}"),
                    MemoryCategory::Core,
                    None,
                )
                .await
                .unwrap();
            }));
        }

        for handle in handles {
            handle.await.unwrap();
        }

        // Should have 6 total entries (1 pre-existing + 5 new)
        assert_eq!(mem.count().await.unwrap(), 6);
    }

    // ── Export (GDPR Art. 20) tests ─────────────────────────

    #[tokio::test]
    async fn export_no_filter_returns_all_entries() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("a", "one", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("b", "two", MemoryCategory::Daily, None)
            .await
            .unwrap();
        mem.store("c", "three", MemoryCategory::Conversation, None)
            .await
            .unwrap();

        let filter = ExportFilter::default();
        let results = mem.export(&filter).await.unwrap();
        assert_eq!(results.len(), 3);
    }

    #[tokio::test]
    async fn export_with_namespace_filter() {
        let (_tmp, mem) = temp_sqlite();
        mem.store_with_metadata(
            "a",
            "ns1 data",
            MemoryCategory::Core,
            None,
            Some("ns1"),
            None,
        )
        .await
        .unwrap();
        mem.store_with_metadata(
            "b",
            "ns2 data",
            MemoryCategory::Core,
            None,
            Some("ns2"),
            None,
        )
        .await
        .unwrap();

        let filter = ExportFilter {
            namespace: Some("ns1".into()),
            ..Default::default()
        };
        let results = mem.export(&filter).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].namespace, "ns1");
    }

    #[tokio::test]
    async fn export_with_session_id_filter() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("a", "sess-a data", MemoryCategory::Core, Some("sess-a"))
            .await
            .unwrap();
        mem.store("b", "sess-b data", MemoryCategory::Core, Some("sess-b"))
            .await
            .unwrap();

        let filter = ExportFilter {
            session_id: Some("sess-a".into()),
            ..Default::default()
        };
        let results = mem.export(&filter).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].key, "a");
    }

    #[tokio::test]
    async fn export_with_category_filter() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("a", "core data", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("b", "daily data", MemoryCategory::Daily, None)
            .await
            .unwrap();

        let filter = ExportFilter {
            category: Some(MemoryCategory::Core),
            ..Default::default()
        };
        let results = mem.export(&filter).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].category, MemoryCategory::Core);
    }

    #[tokio::test]
    async fn export_with_time_range() {
        let (_tmp, mem) = temp_sqlite();
        // Store entries — created_at is set to Local::now() by store
        mem.store("a", "old data", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("b", "new data", MemoryCategory::Core, None)
            .await
            .unwrap();

        // Export with a time range that covers everything
        let filter = ExportFilter {
            since: Some("2000-01-01T00:00:00Z".into()),
            until: Some("2099-12-31T23:59:59Z".into()),
            ..Default::default()
        };
        let results = mem.export(&filter).await.unwrap();
        assert_eq!(results.len(), 2);

        // Export with a time range in the far future (no results)
        let filter = ExportFilter {
            since: Some("2099-01-01T00:00:00Z".into()),
            ..Default::default()
        };
        let results = mem.export(&filter).await.unwrap();
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn export_with_combined_filters() {
        let (_tmp, mem) = temp_sqlite();
        mem.store_with_metadata(
            "a",
            "match",
            MemoryCategory::Core,
            Some("sess-a"),
            Some("ns1"),
            None,
        )
        .await
        .unwrap();
        mem.store_with_metadata(
            "b",
            "no match ns",
            MemoryCategory::Core,
            Some("sess-a"),
            Some("ns2"),
            None,
        )
        .await
        .unwrap();
        mem.store_with_metadata(
            "c",
            "no match sess",
            MemoryCategory::Core,
            None,
            Some("ns1"),
            None,
        )
        .await
        .unwrap();

        let filter = ExportFilter {
            namespace: Some("ns1".into()),
            session_id: Some("sess-a".into()),
            category: Some(MemoryCategory::Core),
            since: Some("2000-01-01T00:00:00Z".into()),
            until: Some("2099-12-31T23:59:59Z".into()),
        };
        let results = mem.export(&filter).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].key, "a");
    }

    #[tokio::test]
    async fn export_empty_database_returns_empty_vec() {
        let (_tmp, mem) = temp_sqlite();
        let filter = ExportFilter::default();
        let results = mem.export(&filter).await.unwrap();
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn export_ordering_is_chronological() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("first", "data1", MemoryCategory::Core, None)
            .await
            .unwrap();
        // Small delay to ensure different timestamps
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        mem.store("second", "data2", MemoryCategory::Core, None)
            .await
            .unwrap();

        let filter = ExportFilter::default();
        let results = mem.export(&filter).await.unwrap();
        assert_eq!(results.len(), 2);
        assert!(
            results[0].timestamp <= results[1].timestamp,
            "Export must be ordered by created_at ASC"
        );
    }

    #[tokio::test]
    async fn export_preserves_field_integrity() {
        let (_tmp, mem) = temp_sqlite();
        mem.store_with_metadata(
            "roundtrip_key",
            "roundtrip content",
            MemoryCategory::Custom("custom_cat".into()),
            Some("sess-rt"),
            Some("ns-rt"),
            Some(0.9),
        )
        .await
        .unwrap();

        let filter = ExportFilter::default();
        let results = mem.export(&filter).await.unwrap();
        assert_eq!(results.len(), 1);
        let e = &results[0];
        assert_eq!(e.key, "roundtrip_key");
        assert_eq!(e.content, "roundtrip content");
        assert_eq!(e.category, MemoryCategory::Custom("custom_cat".into()));
        assert_eq!(e.session_id.as_deref(), Some("sess-rt"));
        assert_eq!(e.namespace, "ns-rt");
        assert_eq!(e.importance, Some(0.9));
    }

    // ── §4.2 Reindex / corruption recovery tests ────────────

    #[tokio::test]
    async fn sqlite_reindex_preserves_data() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("a", "Rust is fast", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("b", "Python is interpreted", MemoryCategory::Core, None)
            .await
            .unwrap();

        mem.reindex().await.unwrap();

        let count = mem.count().await.unwrap();
        assert_eq!(count, 2, "reindex must preserve all entries");

        let entry = mem.get("a").await.unwrap();
        assert!(entry.is_some());
        assert_eq!(entry.unwrap().content, "Rust is fast");
    }

    #[tokio::test]
    async fn sqlite_reindex_idempotent() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("x", "test data", MemoryCategory::Core, None)
            .await
            .unwrap();

        // Multiple reindex calls should be safe
        mem.reindex().await.unwrap();
        mem.reindex().await.unwrap();
        mem.reindex().await.unwrap();

        assert_eq!(mem.count().await.unwrap(), 1);
    }

    // ── SearchMode tests ─────────────────────────────────────────

    #[tokio::test]
    async fn search_mode_bm25_only() {
        let tmp = TempDir::new().unwrap();
        let mem = SqliteMemory::with_embedder(
            "test",
            tmp.path(),
            Arc::new(zeroclaw_providers::embedding::NoopEmbedding),
            0.7,
            0.3,
            1000,
            None,
            SearchMode::Bm25,
        )
        .unwrap();
        mem.store(
            "lang",
            "User prefers Rust programming",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();
        mem.store("food", "User likes pizza", MemoryCategory::Core, None)
            .await
            .unwrap();

        let results = mem.recall("Rust", 10, None, None, None).await.unwrap();
        assert!(!results.is_empty(), "BM25 mode should find keyword matches");
        assert!(
            results.iter().any(|e| e.content.contains("Rust")),
            "BM25 should match on keyword 'Rust'"
        );
    }

    #[tokio::test]
    async fn search_mode_embedding_only() {
        let tmp = TempDir::new().unwrap();
        // NoopEmbedding returns None, so embedding-only mode will fall back to LIKE
        let mem = SqliteMemory::with_embedder(
            "test",
            tmp.path(),
            Arc::new(zeroclaw_providers::embedding::NoopEmbedding),
            0.7,
            0.3,
            1000,
            None,
            SearchMode::Embedding,
        )
        .unwrap();
        mem.store(
            "lang",
            "User prefers Rust programming",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();

        // With NoopEmbedding, vector search returns empty, and FTS is skipped.
        // The recall method falls back to LIKE search.
        let results = mem.recall("Rust", 10, None, None, None).await.unwrap();
        // LIKE fallback should still find it
        assert!(
            results.iter().any(|e| e.content.contains("Rust")),
            "Embedding mode with noop should fall back to LIKE and still find results"
        );
    }

    #[tokio::test]
    async fn search_mode_hybrid_default() {
        let tmp = TempDir::new().unwrap();
        let mem = SqliteMemory::new("test", tmp.path()).unwrap();
        // Default search mode should be Hybrid
        assert_eq!(mem.search_mode, SearchMode::Hybrid);

        mem.store(
            "lang",
            "User prefers Rust programming",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();

        let results = mem.recall("Rust", 10, None, None, None).await.unwrap();
        assert!(!results.is_empty(), "Hybrid mode should find results");
    }

    #[tokio::test]
    async fn get_returns_alias_text_in_agent_alias_and_uuid_in_agent_id() {
        let (_tmp, mem) = temp_sqlite();
        let alpha_uuid = mem.ensure_agent_uuid("clamps").await.unwrap();
        mem.store_with_agent(
            "row1",
            "v",
            MemoryCategory::Core,
            None,
            None,
            None,
            Some(&alpha_uuid),
        )
        .await
        .unwrap();

        let entry = mem.get("row1").await.unwrap().expect("row1 must exist");
        assert_eq!(
            entry.agent_alias.as_deref(),
            Some("clamps"),
            "agent_alias must carry the human-readable alias, not the UUID"
        );
        assert_eq!(
            entry.agent_id.as_deref(),
            Some(alpha_uuid.as_str()),
            "agent_id must carry the raw UUID FK so scoping equality works"
        );
        assert_ne!(
            entry.agent_alias, entry.agent_id,
            "alias and id must differ on a SQL backend"
        );
    }

    #[tokio::test]
    async fn list_returns_alias_text_for_every_row() {
        let (_tmp, mem) = temp_sqlite();
        let a = mem.ensure_agent_uuid("clamps").await.unwrap();
        let b = mem.ensure_agent_uuid("glados").await.unwrap();
        for (key, owner) in [("r1", &a), ("r2", &b)] {
            mem.store_with_agent(
                key,
                "v",
                MemoryCategory::Core,
                None,
                None,
                None,
                Some(owner),
            )
            .await
            .unwrap();
        }

        let mut rows = mem.list(None, None).await.unwrap();
        rows.sort_by(|x, y| x.key.cmp(&y.key));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].agent_alias.as_deref(), Some("clamps"));
        assert_eq!(rows[1].agent_alias.as_deref(), Some("glados"));
        assert!(
            rows.iter().all(|r| r.agent_id.is_some()),
            "every row should carry agent_id"
        );
    }

    // ── session_id migration ──────────────────────────────────────

    #[tokio::test]
    async fn migrates_legacy_session_ids_to_sanitized_form() {
        let tmp = TempDir::new().unwrap();
        let raw_sid = "slack_C123_1.2_user one";
        let sanitized = sanitize_session_key(raw_sid);
        assert_ne!(
            raw_sid, sanitized,
            "test only meaningful when sanitization changes the value"
        );

        {
            let mem = SqliteMemory::new("test", tmp.path()).unwrap();
            mem.store(
                "legacy_key",
                "stored before sanitize fix",
                MemoryCategory::Conversation,
                Some(raw_sid),
            )
            .await
            .unwrap();
            let pre = mem.list(None, Some(raw_sid)).await.unwrap();
            assert_eq!(pre.len(), 1, "raw session_id should match before migration");
        }

        let mem = SqliteMemory::new("test", tmp.path()).unwrap();

        let by_sanitized = mem.list(None, Some(&sanitized)).await.unwrap();
        assert_eq!(
            by_sanitized.len(),
            1,
            "row must be discoverable via sanitized session_id"
        );
        assert_eq!(by_sanitized[0].key, "legacy_key");

        let by_raw = mem.list(None, Some(raw_sid)).await.unwrap();
        assert!(
            by_raw.is_empty(),
            "raw form must no longer match after migration"
        );
    }

    #[tokio::test]
    async fn session_id_migration_is_idempotent() {
        let tmp = TempDir::new().unwrap();
        let sanitized = sanitize_session_key("slack_C123_1.2_user");

        {
            let mem = SqliteMemory::new("test", tmp.path()).unwrap();
            mem.store("k", "v", MemoryCategory::Core, Some(&sanitized))
                .await
                .unwrap();
        }

        for _ in 0..3 {
            let mem = SqliteMemory::new("test", tmp.path()).unwrap();
            let entries = mem.list(None, Some(&sanitized)).await.unwrap();
            assert_eq!(entries.len(), 1);
        }
    }

    #[tokio::test]
    async fn session_id_migration_leaves_null_rows_untouched() {
        let tmp = TempDir::new().unwrap();

        {
            let mem = SqliteMemory::new("test", tmp.path()).unwrap();
            mem.store("global", "no session", MemoryCategory::Core, None)
                .await
                .unwrap();
        }

        let mem = SqliteMemory::new("test", tmp.path()).unwrap();
        let entry = mem.get("global").await.unwrap().expect("row should exist");
        assert!(entry.session_id.is_none());
    }

    #[tokio::test]
    async fn sqlite_timestamp_loading_is_rfc3339_round_trippable() {
        let (_tmp, mem) = temp_sqlite();
        mem.store(
            "ts-key-1",
            "content one",
            MemoryCategory::Core,
            Some("sess-7694"),
        )
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        mem.store(
            "ts-key-2",
            "content two",
            MemoryCategory::Core,
            Some("sess-7694"),
        )
        .await
        .unwrap();

        let entries = mem.list(None, Some("sess-7694")).await.unwrap();
        assert_eq!(entries.len(), 2);
        for entry in &entries {
            // RFC 3339 / ISO 8601 with timezone designator and millisecond
            // precision — chrono's default serialization. Anything else
            // would mean the schema or row mapper silently changed.
            let parsed =
                chrono::DateTime::parse_from_rfc3339(&entry.timestamp).unwrap_or_else(|err| {
                    panic!(
                        "entry {:?} returned non-RFC3339 timestamp {:?}: {err}",
                        entry.key, entry.timestamp
                    )
                });
            // Round-trip must preserve the original instant.
            assert_eq!(parsed.to_rfc3339(), entry.timestamp);
        }
    }

    #[tokio::test]
    async fn sqlite_session_metadata_ordering_is_stable_descending() {
        let (_tmp, mem) = temp_sqlite();
        let keys = ["ord-a", "ord-b", "ord-c", "ord-d"];
        for key in keys {
            mem.store(key, "body", MemoryCategory::Core, Some("sess-order"))
                .await
                .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        // First read: capture the ordering.
        let first = mem.list(None, Some("sess-order")).await.unwrap();
        assert_eq!(first.len(), keys.len());
        let first_order: Vec<&str> = first.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(
            first_order,
            vec!["ord-d", "ord-c", "ord-b", "ord-a"],
            "list() must order rows by updated_at DESC (newest first)"
        );

        // Second read with no writes in between: order must be identical.
        let second = mem.list(None, Some("sess-order")).await.unwrap();
        let second_order: Vec<&str> = second.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(
            first_order, second_order,
            "ordering must be stable across reads"
        );

        // And every row must carry the session metadata we asked for.
        for entry in &first {
            assert_eq!(entry.session_id.as_deref(), Some("sess-order"));
        }
    }

    #[tokio::test]
    async fn sqlite_session_metadata_ordering_ties_are_deterministic() {
        let (_tmp, mem) = temp_sqlite();
        mem.store("tie-x", "x", MemoryCategory::Core, Some("sess-tie"))
            .await
            .unwrap();
        mem.store("tie-y", "y", MemoryCategory::Core, Some("sess-tie"))
            .await
            .unwrap();

        let tied_ts = "2026-06-19T00:00:00.000000000+00:00";
        {
            let conn = mem.connection().lock();
            conn.execute(
                "UPDATE memories SET created_at = ?1, updated_at = ?1 \
                 WHERE key IN (?2, ?3)",
                rusqlite::params![tied_ts, "tie-x", "tie-y"],
            )
            .unwrap();
        }

        let first = mem.list(None, Some("sess-tie")).await.unwrap();
        assert_eq!(first.len(), 2);

        // Lock in that a tie really occurred. Without this, the test
        // degrades into a generic "stable order" check and the
        // function name overstates what it covers.
        assert_eq!(
            first[0].timestamp, first[1].timestamp,
            "expected both rows to share the forced updated_at"
        );
        assert_eq!(first[0].timestamp, tied_ts);

        // Capture the order once.
        let snapshot: Vec<String> = first.iter().map(|e| e.key.clone()).collect();

        // Five more reads must all agree with the snapshot. If ordering
        // were non-deterministic at a tied timestamp, this would flake.
        for _ in 0..5 {
            let again = mem.list(None, Some("sess-tie")).await.unwrap();
            let again_keys: Vec<String> = again.iter().map(|e| e.key.clone()).collect();
            assert_eq!(
                again_keys, snapshot,
                "list() must yield a deterministic order across reads"
            );
        }
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn namespace_authority_waits_for_real_storage_before_disclosure() {
        for query in ["", "*", "needle"] {
            let tmp = tempfile::tempdir().unwrap();
            let memory = Arc::new(SqliteMemory::new("agent", tmp.path()).unwrap());
            memory
                .store_with_metadata(
                    "private",
                    "needle private",
                    MemoryCategory::Core,
                    None,
                    Some("discord.owner"),
                    None,
                )
                .await
                .unwrap();
            let policy = Arc::new(parking_lot::RwLock::new(vec!["discord.owner".to_string()]));
            let policy_reader = Arc::clone(&policy);
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let authority: Arc<NamespaceAuthority> = Arc::new(move |effect| {
                let grant = policy_reader.read();
                entered_tx.send(()).unwrap();
                effect(&grant);
            });
            let handle = {
                let _conn = memory.conn.lock();
                let worker_memory = Arc::clone(&memory);
                let handle = zeroclaw_spawn::spawn!(async move {
                    worker_memory
                        .recall_with_namespace_authority(authority, query, 1, None, None, None)
                        .await
                        .unwrap()
                });
                assert!(
                    entered_rx
                        .recv_timeout(std::time::Duration::from_millis(50))
                        .is_err()
                );
                policy.write().clear();
                handle
            };
            assert!(handle.await.unwrap().is_empty());
            let visible = memory
                .recall_in_namespaces(&["discord.owner".to_string()], query, 1, None, None, None)
                .await
                .unwrap();
            assert_eq!(visible.len(), 1);
        }
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn namespace_authority_follows_external_sqlite_read_wait() {
        for query in ["", "needle"] {
            let tmp = tempfile::tempdir().unwrap();
            let memory = Arc::new(SqliteMemory::new("agent", tmp.path()).unwrap());
            memory
                .store_with_metadata(
                    "private",
                    "needle private",
                    MemoryCategory::Core,
                    None,
                    Some("discord.owner"),
                    None,
                )
                .await
                .unwrap();
            memory
                .conn
                .lock()
                .pragma_update(None, "journal_mode", "DELETE")
                .unwrap();
            let blocker = Connection::open(tmp.path().join("memory/brain.db")).unwrap();
            blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();
            let policy = Arc::new(parking_lot::RwLock::new(vec!["discord.owner".to_string()]));
            let reader = Arc::clone(&policy);
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let authority: Arc<NamespaceAuthority> = Arc::new(move |effect| {
                let grant = reader.read();
                entered_tx.send(()).unwrap();
                effect(&grant);
            });
            let worker_memory = Arc::clone(&memory);
            let task = zeroclaw_spawn::spawn!(async move {
                worker_memory
                    .recall_with_namespace_authority(authority, query, 1, None, None, None)
                    .await
                    .unwrap()
            });
            assert!(
                entered_rx
                    .recv_timeout(std::time::Duration::from_millis(50))
                    .is_err()
            );
            policy.write().clear();
            blocker.execute_batch("ROLLBACK").unwrap();
            assert!(task.await.unwrap().is_empty());
            assert_eq!(
                memory
                    .recall_in_namespaces(
                        &["discord.owner".to_string()],
                        query,
                        1,
                        None,
                        None,
                        None
                    )
                    .await
                    .unwrap()
                    .len(),
                1
            );
        }
    }

    #[tokio::test]
    async fn time_bounded_recall_compares_rfc3339_instants() {
        let (_tmp, mem) = temp_sqlite();
        let scope = PrincipalScope::new("user:alice");
        // `store` writes `Local::now().to_rfc3339()`, so the stored offset
        // follows the host time zone while callers usually pass UTC bounds.
        let rows = [
            ("a", "2026-09-26T12:00:00+08:00"), // 04:00Z, the since bound
            ("b", "2026-09-26T04:30:00.123456789+00:00"), // inside
            ("c", "2026-09-26T01:00:00-04:00"), // 05:00Z, the until bound
            ("d", "2026-09-26T04:30:00+08:00"), // the previous day in UTC
            ("e", "2026-09-26T05:00:00.001Z"),  // 1ms after the window
        ];
        for (key, _) in rows {
            let content = format!("meeting {key}");
            mem.store(key, &content, MemoryCategory::Core, None)
                .await
                .unwrap();
            mem.store_for_principal(&scope, key, &content, MemoryCategory::Core, None)
                .await
                .unwrap();
        }
        {
            let conn = mem.connection().lock();
            for (key, created_at) in rows {
                conn.execute(
                    "UPDATE memories SET created_at = ?1 WHERE content = ?2",
                    params![created_at, format!("meeting {key}")],
                )
                .unwrap();
            }
        }

        let since = "2026-09-26T04:00:00Z";
        let until = "2026-09-26T05:00:00Z";
        let keys = |entries: Vec<MemoryEntry>| {
            let mut keys: Vec<_> = entries.into_iter().map(|e| e.key).collect();
            keys.sort();
            keys
        };
        let filter = ExportFilter {
            since: Some(since.into()),
            until: Some(until.into()),
            ..Default::default()
        };
        let results = [
            (
                "recent",
                keys(
                    mem.recall("*", 10, None, Some(since), Some(until))
                        .await
                        .unwrap(),
                ),
            ),
            (
                "keyword",
                keys(
                    mem.recall("meeting", 10, None, Some(since), Some(until))
                        .await
                        .unwrap(),
                ),
            ),
            ("export", keys(mem.export(&filter).await.unwrap())),
            (
                "principal recall",
                keys(
                    mem.recall_for_principal(&scope, "meeting", 10, None, Some(since), Some(until))
                        .await
                        .unwrap(),
                ),
            ),
            (
                "principal export",
                keys(mem.export_for_principal(&scope, &filter).await.unwrap()),
            ),
        ];
        for (path, keys) in results {
            assert_eq!(keys, ["a", "b", "c"], "{path} path");
        }
    }
}
