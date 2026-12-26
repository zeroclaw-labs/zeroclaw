//! Experimental native Turso memory for a separate, local store.
pub(super) mod semantic;
use crate::traits::{ExportFilter, PrincipalScope, is_recent_recall_query};
use crate::{Memory, MemoryCategory, MemoryEntry, PolicyEnforcer};
use ::turso::transaction::{Transaction, TransactionBehavior};
use ::turso::{Connection, Database, Row, Rows, Statement, Value, params};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use uuid::Uuid;
use zeroclaw_api::attribution::{Attributable, MemoryKind, Role};
use zeroclaw_config::schema::TursoJournalMode;

pub(crate) struct TursoMemory {
    journal_mode: TursoJournalMode,
    root: std::path::PathBuf,
    pub(super) search: Option<semantic::Search>,
    db: tokio::sync::OnceCell<Database>,
    // At most one idle keyword reader, keyed by parameterized SQL, not by scope or text.
    // A checked-out statement owns its connection; overlapping calls never share a cursor.
    idle_keyword: parking_lot::Mutex<Option<(String, Statement)>>,
}

impl Attributable for TursoMemory {
    fn role(&self) -> Role {
        Role::Memory(MemoryKind::Turso)
    }
    fn alias(&self) -> &str {
        "turso"
    }
}

const COLUMNS: &str = "id,key,content,category,created_at,session_id,namespace,importance,agent";
const META: &str = "(SELECT alias FROM agents WHERE id=agent),kind,pinned,tenant";
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS agents (id TEXT NOT NULL PRIMARY KEY,alias TEXT NOT NULL UNIQUE,created_at TEXT NOT NULL);
CREATE TABLE store_version(version INTEGER PRIMARY KEY);
INSERT INTO store_version VALUES(1);
CREATE TABLE IF NOT EXISTS shared (
    id TEXT NOT NULL PRIMARY KEY, key TEXT NOT NULL, content TEXT NOT NULL,
    category TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
    session_id TEXT, namespace TEXT, importance REAL, agent TEXT NOT NULL REFERENCES agents(id),
    kind TEXT, pinned INTEGER NOT NULL DEFAULT 0,
    tenant TEXT, superseded_by TEXT, UNIQUE(agent,key)
);
CREATE INDEX IF NOT EXISTS shared_fts ON shared USING fts(key,content);
-- Private text must never enter the shared full-text index. A NULL tenant
-- and an empty tenant are distinct scopes; both indexes enforce uniqueness.
CREATE TABLE IF NOT EXISTS private (
    id TEXT NOT NULL PRIMARY KEY, key TEXT NOT NULL, content TEXT NOT NULL,
    category TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
    session_id TEXT, namespace TEXT NOT NULL, importance REAL DEFAULT 0.5, agent TEXT NOT NULL REFERENCES agents(id),
    kind TEXT, pinned INTEGER NOT NULL DEFAULT 0, superseded_by TEXT,
    owner TEXT NOT NULL, tenant TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS private_no_tenant ON private(owner,agent,namespace,key) WHERE tenant IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS private_in_tenant ON private(owner,agent,namespace,tenant,key) WHERE tenant IS NOT NULL;
";
const SHARED_UPSERT: &str = "INSERT INTO shared(id,key,content,category,created_at,updated_at,session_id,namespace,importance,agent)
    VALUES(?1,?2,?3,?4,?5,?5,?6,?7,?8,?9) ON CONFLICT(agent,key) DO UPDATE SET
    content=excluded.content, category=excluded.category, updated_at=excluded.updated_at,
    session_id=excluded.session_id, namespace=excluded.namespace, importance=excluded.importance, kind=NULL,pinned=0,tenant=NULL";
const PRIVATE_SCOPE: &str =
    "owner=?1 AND agent=(SELECT id FROM agents WHERE alias=?2) AND namespace=?3 AND tenant IS ?4";
fn scope_params(s: &PrincipalScope) -> Vec<Value> {
    vec![
        s.principal_id.as_str().into(),
        s.agent_alias.as_deref().unwrap_or("default").into(),
        s.namespace.as_deref().unwrap_or("default").into(),
        s.tenant_id.as_deref().into(),
    ]
}
fn entry(row: Row, scope: Option<&PrincipalScope>) -> Result<MemoryEntry> {
    let agent: String = row.get(8)?;
    let category: String = row.get(3)?;
    Ok(MemoryEntry {
        id: row.get(0)?,
        key: row.get(1)?,
        content: row.get(2)?,
        category: match category.as_str() {
            "core" => MemoryCategory::Core,
            "daily" => MemoryCategory::Daily,
            "conversation" => MemoryCategory::Conversation,
            _ => MemoryCategory::Custom(category),
        },
        timestamp: row.get(4)?,
        session_id: row.get(5)?,
        namespace: row
            .get::<Option<String>>(6)?
            .unwrap_or_else(|| "default".into()),
        importance: row.get(7)?,
        agent_alias: Some(row.get(11)?),
        agent_id: Some(agent),
        principal_id: scope.map(|s| s.principal_id.clone()),
        tenant_id: row.get(14)?,
        score: row.get(9)?,
        superseded_by: row.get(10)?,
        kind: row
            .get::<Option<String>>(12)?
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?,
        pinned: row.get::<i64>(13)? != 0,
    })
}

/// Only a standalone token followed by one `*` is prefix syntax. Everything
/// else (including Markdown emphasis) goes through the index as quoted text.
fn terms(input: &str) -> String {
    input
        .split_whitespace()
        .map(|word| {
            word.strip_suffix('*')
                .and_then(prefix_clause)
                .unwrap_or_else(|| {
                    format!("\"{}\"", word.replace('\\', "\\\\").replace('"', "\\\""))
                })
        })
        .collect::<Vec<_>>()
        .join(" OR ")
}

fn prefix_clause(token: &str) -> Option<String> {
    let prefix: String = token.chars().flat_map(char::to_lowercase).collect();
    // Both range bounds must survive the Turso default analyzer as single tokens.
    if prefix.len() >= 40 || !prefix.chars().all(char::is_alphanumeric) {
        return None;
    }
    let mut upper = prefix.clone();
    let last = upper.pop()?;
    let next = (u32::from(last) + 1..=u32::from(char::MAX))
        .filter_map(char::from_u32)
        .find(|c| c.is_alphanumeric() && c.to_lowercase().eq(std::iter::once(*c)))?;
    upper.push(next);
    (upper.len() < 40)
        .then(|| format!("(key:[{prefix} TO {upper}}} OR content:[{prefix} TO {upper}}})"))
}

const USER_OBJECT_COUNT: &str = "SELECT count(*) FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*' AND name <> '__turso_internal_mvcc_meta'";

async fn has_preview_schema(conn: &Connection, search: Option<&semantic::Search>) -> Result<bool> {
    let count: i64 = conn
        .prepare(USER_OBJECT_COUNT)
        .await?
        .query_row(())
        .await?
        .get(0)?;
    if count == 0 {
        return Ok(false);
    }
    let version: i64 = conn
        .prepare("SELECT version FROM store_version")
        .await?
        .query_row(())
        .await?
        .get(0)?;
    match (version, search) {
        (1, None) => (),
        (2, Some(s)) => s.verify_identity(conn).await?,
        (1 | 2, _) => anyhow::bail!(
            "keyword and embedding Turso previews require separate fresh stores; no implicit conversion"
        ),
        _ => anyhow::bail!("unsupported Turso memory schema {version}"),
    }
    Ok(true)
}

impl TursoMemory {
    pub(crate) fn new(root: &std::path::Path, journal_mode: TursoJournalMode) -> Self {
        Self {
            journal_mode,
            root: root.to_owned(),
            search: None,
            db: tokio::sync::OnceCell::new(),
            idle_keyword: parking_lot::Mutex::new(None),
        }
    }

    pub(super) async fn open(&self) -> Result<()> {
        // Verify the identity table as well as the store version. Prepare the
        // schema probe without reading an agent row or inventing an identity.
        self.connection()
            .await?
            .prepare("SELECT id,alias FROM agents LIMIT 0")
            .await?;
        Ok(())
    }

    async fn connection(&self) -> Result<Connection> {
        let db = self
            .db
            .get_or_try_init(|| async {
                std::fs::create_dir_all(&self.root)?;
                let dir = self.root.canonicalize()?.join("turso-memory");
                crate::sqlite_permissions::ensure_owner_only_dir(&dir)?;
                // The engine opens its own main file and sidecars by name. Admit
                // regular files only, inside the owner-only directory.
                for entry in std::fs::read_dir(&dir)? {
                    let metadata = std::fs::symlink_metadata(entry?.path())?;
                    ensure!(
                        metadata.is_file(),
                        "unexpected entry in Turso memory directory"
                    );
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        ensure!(
                            metadata.nlink() == 1
                                && metadata.uid() == std::fs::metadata(&dir)?.uid(),
                            "unexpected Turso file owner or link count"
                        );
                    }
                }
                let path = dir.join("memory.db");
                let db = ::turso::Builder::new_local(path.to_str().context("non-UTF8 Turso path")?)
                    .experimental_index_method(true)
                    .build()
                    .await?;
                let mut c = db.connect()?;
                c.busy_timeout(std::time::Duration::from_secs(5))?;
                c.execute("PRAGMA synchronous=FULL", ()).await?;
                let mut mode = c.prepare("PRAGMA journal_mode").await?;
                let current: String = mode.query_row(()).await?.get(0)?;
                let requested = match self.journal_mode {
                    TursoJournalMode::Mvcc => "mvcc",
                    TursoJournalMode::Wal => "wal",
                };
                if !current.eq_ignore_ascii_case(requested) {
                    let existing: i64 = c
                        .prepare(USER_OBJECT_COUNT)
                        .await?
                        .query_row(())
                        .await?
                        .get(0)?;
                    ensure!(
                        existing == 0,
                        "Turso store uses journal_mode={current}, but memory.turso_journal_mode={requested}; use its original mode or a fresh data directory"
                    );
                    let enabled: String = c
                        .prepare(format!("PRAGMA journal_mode={requested}"))
                        .await?
                        .query_row(())
                        .await?
                        .get(0)?;
                    ensure!(
                        enabled.eq_ignore_ascii_case(requested),
                        "Turso requested journal_mode={requested}, engine returned {enabled}"
                    );
                }
                let probe = c.transaction().await?;
                let initialized = has_preview_schema(&probe, self.search.as_ref()).await?;
                probe.commit().await?;
                if !initialized {
                    // Only creation needs the writer lock. Recheck after acquiring it:
                    // another opener may have initialized the store since the read.
                    let tx = c
                        .transaction_with_behavior(
                            TransactionBehavior::Immediate,
                        )
                        .await?;
                    if !has_preview_schema(&tx, self.search.as_ref()).await? {
                        tx.execute_batch(SCHEMA).await?;
                        if let Some(s) = &self.search {
                            s.initialize(&tx).await?;
                        }
                    }
                    tx.commit().await?;
                }
                Ok::<_, anyhow::Error>(db)
            })
            .await?;
        let conn = db.connect()?;
        conn.execute("PRAGMA foreign_keys=ON", ()).await?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute("PRAGMA synchronous=FULL", ()).await?;
        Ok(conn)
    }
    async fn read(
        &self,
        sql: String,
        args: Vec<Value>,
        scope: Option<&PrincipalScope>,
    ) -> Result<Vec<MemoryEntry>> {
        let conn = self.connection().await?;
        Self::collect_rows(conn.query(sql, args).await?, scope).await
    }

    async fn keyword_read(&self, sql: String, args: Vec<Value>) -> Result<Vec<MemoryEntry>> {
        let idle = self.idle_keyword.lock().take();
        let mut stmt = match idle.filter(|(shape, _)| shape == &sql) {
            Some((_, stmt)) => stmt,
            None => self.connection().await?.prepare(&sql).await?,
        };
        // On cancellation or any error, drop the reader instead of recycling its state.
        let hits = Self::collect_rows(stmt.query(args).await?, None).await?;
        stmt.reset()?; // Clear bindings before returning an idle reader to the slot.
        let displaced = self.idle_keyword.lock().replace((sql, stmt));
        drop(displaced); // Release the other connection outside the lock.
        Ok(hits)
    }

    async fn collect_rows(
        mut rows: Rows,
        scope: Option<&PrincipalScope>,
    ) -> Result<Vec<MemoryEntry>> {
        let mut result = Vec::new();
        while let Some(row) = rows.next().await? {
            result.push(entry(row, scope)?);
        }
        Ok(result)
    }
    async fn lookup(&self, key: &str, agent: Option<&str>) -> Result<Option<MemoryEntry>> {
        let mut sql = format!("SELECT {COLUMNS},NULL,superseded_by,{META} FROM shared WHERE key=?");
        let mut args = vec![key.into()];
        predicate(&mut sql, &mut args, "agent=?", agent);
        sql.push_str(" LIMIT 1");
        Ok(self.read(sql, args, None).await?.pop())
    }
    async fn private_read(
        &self,
        scope: &PrincipalScope,
        filter: &ExportFilter,
        key: Option<&str>,
        text: Option<&str>,
        limit: Option<usize>,
        export: bool,
    ) -> Result<Vec<MemoryEntry>> {
        let mut sql = format!(
            "SELECT {COLUMNS},NULL,superseded_by,{META} FROM private WHERE {PRIVATE_SCOPE}"
        );
        let mut args = scope_params(scope);
        if !export && key.is_none() {
            sql.push_str(" AND superseded_by IS NULL");
        }
        predicate(&mut sql, &mut args, "key=?", key);
        predicate(
            &mut sql,
            &mut args,
            "namespace=?",
            filter.namespace.as_deref(),
        );
        predicate(
            &mut sql,
            &mut args,
            "session_id=?",
            filter.session_id.as_deref(),
        );
        predicate(
            &mut sql,
            &mut args,
            "category=?",
            filter.category.as_ref().map(ToString::to_string).as_deref(),
        );
        created_at_bounds(
            &mut sql,
            &mut args,
            filter.since.as_deref(),
            filter.until.as_deref(),
        );
        if let Some(text) = text.filter(|s| !is_recent_recall_query(s)) {
            let literal = text
                .trim()
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            predicate(
                &mut sql,
                &mut args,
                "content LIKE ? ESCAPE '\\'",
                Some(&format!("%{literal}%")),
            );
        }
        sql.push_str(if export {
            " ORDER BY created_at,id"
        } else {
            " ORDER BY updated_at DESC,id"
        });
        if let Some(n) = limit {
            sql.push_str(" LIMIT ?");
            args.push(i64::try_from(n)?.into());
        }
        self.read(sql, args, Some(scope)).await
    }
}
fn predicate(sql: &mut String, args: &mut Vec<Value>, fixed: &str, value: Option<&str>) {
    if let Some(v) = value {
        sql.push_str(" AND ");
        sql.push_str(fixed);
        args.push(v.into());
    }
}

async fn scope_count(
    conn: &Connection,
    namespace: Option<&str>,
    category: Option<&MemoryCategory>,
) -> Result<u64> {
    let mut args = Vec::new();
    let mut shared = "SELECT count(*) FROM shared WHERE superseded_by IS NULL".to_string();
    predicate(&mut shared, &mut args, "namespace=?", namespace);
    predicate(
        &mut shared,
        &mut args,
        "category=?",
        category.map(ToString::to_string).as_deref(),
    );
    let private = shared.replacen("FROM shared", "FROM private", 1);
    let sql = format!("SELECT ({shared}) + ({private})");
    args.extend_from_within(..);
    Ok(conn
        .prepare(sql)
        .await?
        .query_row(args)
        .await?
        .get::<i64>(0)?
        .try_into()?)
}

// The scanner's preflight can race another writer. Reserve the writer before
// looking up the active row, even in MVCC: concurrent snapshots can both see
// the last free slot. Only an unchanged scope keeps its slot if limits fell.
async fn begin_limited_store<'a>(
    conn: &'a mut Connection,
    policy: &PolicyEnforcer,
    agent: &str,
    principal: Option<&PrincipalScope>,
    key: &str,
    namespace: &str,
    category: &MemoryCategory,
) -> Result<Transaction<'a>> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .await?;
    // Match the upsert's UUID and uniqueness predicates, including NULL vs
    // empty tenant. Shared and private rows consume the same quota, not the same key.
    let mut rows = if let Some(scope) = principal {
        tx.query(
            "SELECT namespace,category FROM private WHERE owner=?1 AND agent=?2
             AND namespace=?3 AND tenant IS ?4 AND key=?5 AND superseded_by IS NULL",
            params![
                scope.principal_id.as_str(),
                agent,
                namespace,
                scope.tenant_id.as_deref(),
                key
            ],
        )
        .await?
    } else {
        tx.query(
            "SELECT namespace,category FROM shared
             WHERE agent=?1 AND key=?2 AND superseded_by IS NULL",
            [agent, key],
        )
        .await?
    };
    let (same_namespace, same_category) = match rows.next().await? {
        Some(row) => (
            row.get::<Option<String>>(0)?.as_deref() == Some(namespace),
            row.get::<String>(1)? == category.to_string(),
        ),
        None => (false, false),
    };
    drop(rows);
    if policy.limits_namespaces() && !same_namespace {
        let n = scope_count(&tx, Some(namespace), None).await?;
        policy
            .check_namespace_limit(n.try_into()?)
            .map_err(|e| e.store_error(key, namespace))?;
    }
    if policy.limits_categories() && !same_category {
        let n = scope_count(&tx, None, Some(category)).await?;
        policy
            .check_category_limit(n.try_into()?)
            .map_err(|e| e.store_error(key, namespace))?;
    }
    Ok(tx)
}

// Match SQLite's inclusive time bounds before ranking or LIMIT. A timestamp
// and its bound can use different offsets. Keep text ordering for legacy values
// the engine cannot parse, reusing the same bound parameter in both comparisons.
fn created_at_bounds(
    sql: &mut String,
    args: &mut Vec<Value>,
    since: Option<&str>,
    until: Option<&str>,
) {
    for (op, bound) in [(">=", since), ("<=", until)] {
        if let Some(value) = bound {
            args.push(value.into());
            let idx = args.len();
            sql.push_str(&format!(
                " AND COALESCE(julianday(created_at) {op} julianday(?{idx}), created_at {op} ?{idx})"
            ));
        }
    }
}

struct RecallScope<'a> {
    agents: &'a [&'a str],
    sid: Option<&'a str>,
    since: Option<&'a str>,
    until: Option<&'a str>,
}
impl RecallScope<'_> {
    fn append(&self, sql: &mut String, args: &mut Vec<Value>, vector_live: bool) {
        if !self.agents.is_empty() {
            sql.push_str(" AND agent IN (");
            sql.push_str(&vec!["?"; self.agents.len()].join(","));
            sql.push(')');
            args.extend(self.agents.iter().map(|&a| Value::from(a)));
        }
        // Match SQLite: only vector-backed recall admits sessionless durable facts.
        let session = if vector_live {
            "(session_id=? OR (session_id IS NULL AND category IN ('core','daily')))"
        } else {
            "session_id=?"
        };
        predicate(sql, args, session, self.sid);
        created_at_bounds(sql, args, self.since, self.until);
    }
}

#[async_trait]
impl Memory for TursoMemory {
    fn name(&self) -> &str {
        "turso"
    }
    async fn ensure_agent_uuid(&self, alias: &str) -> Result<String> {
        let c = self.connection().await?;
        let mut q = c.prepare("SELECT id FROM agents WHERE alias=?").await?;
        let mut rows = q.query([alias]).await?;
        if let Some(row) = rows.next().await? {
            return Ok(row.get(0)?);
        }
        drop(rows);
        c.execute(
            "INSERT INTO agents(id,alias,created_at) VALUES(?,?,?) ON CONFLICT(alias) DO NOTHING",
            params![
                Uuid::new_v4().to_string(),
                alias,
                chrono::Utc::now().to_rfc3339()
            ],
        )
        .await?;
        Ok(q.query_row([alias]).await?.get(0)?)
    }
    async fn store(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
    ) -> Result<()> {
        self.store_with_agent(key, content, category, session_id, None, None, None)
            .await
    }
    async fn store_with_metadata(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        namespace: Option<&str>,
        importance: Option<f64>,
    ) -> Result<()> {
        self.store_with_agent(
            key, content, category, session_id, namespace, importance, None,
        )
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
    ) -> Result<()> {
        ensure!(!key.starts_with("p|"), "reserved private key prefix");
        let owner = match agent_id {
            Some(id) => id.to_owned(),
            None => self.ensure_agent_uuid("default").await?,
        };
        let namespace = namespace.unwrap_or("default");
        let now = chrono::Utc::now().to_rfc3339();
        let args = params![
            Uuid::new_v4().to_string(),
            key,
            content,
            category.to_string(),
            now,
            session_id,
            namespace,
            importance.unwrap_or(0.5),
            owner.as_str()
        ];
        let mut c = self.connection().await?;
        let tx = if let Some(policy) = PolicyEnforcer::current_store() {
            begin_limited_store(&mut c, &policy, &owner, None, key, namespace, &category).await?
        } else {
            c.transaction_with_behavior(match self.journal_mode {
                TursoJournalMode::Mvcc => TransactionBehavior::Concurrent,
                TursoJournalMode::Wal => TransactionBehavior::Immediate,
            })
            .await?
        };
        // A retired key identifies history. Do not overwrite it with a new note
        // that would be invisible to both recall and embedding repair.
        let edit = if self.search.is_some() {
            semantic::ON_EDIT
        } else {
            ""
        };
        let changed = tx
            .execute(
                format!("{SHARED_UPSERT}{edit} WHERE shared.superseded_by IS NULL"),
                args,
            )
            .await?;
        ensure!(
            changed == 1,
            "cannot overwrite a superseded memory; use a new key"
        );
        if let Some(search) = &self.search {
            let pending = search.pending(&tx, &owner, key).await?;
            tx.commit().await?;
            drop(c);
            if let Some((id, rev)) = pending {
                search.embed_committed(self, &id, rev, content).await?;
            }
        } else {
            tx.commit().await?;
        }
        Ok(())
    }
    async fn recall(
        &self,
        q: &str,
        n: usize,
        sid: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        self.recall_for_agents(&[], q, n, sid, since, until).await
    }
    async fn recall_for_agents(
        &self,
        agents: &[&str],
        q: &str,
        n: usize,
        sid: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        if n == 0 {
            return Ok(vec![]);
        }
        let recent = is_recent_recall_query(q);
        let scope = RecallScope {
            agents,
            sid,
            since,
            until,
        };
        if !recent && let Some(search) = &self.search {
            return search.recall(self, &scope, q, n).await;
        }
        let (mut sql, mut args) = if recent {
            (
                format!(
                    "SELECT {COLUMNS},NULL AS score,superseded_by,{META} FROM shared WHERE superseded_by IS NULL"
                ),
                vec![],
            )
        } else {
            (
                format!(
                    "SELECT {COLUMNS},fts_score(key,content,?1) AS score,superseded_by,{META} FROM shared WHERE fts_match(key,content,?1) AND superseded_by IS NULL"
                ),
                vec![terms(q).into()],
            )
        };
        scope.append(&mut sql, &mut args, false);
        sql.push_str(if recent {
            " ORDER BY updated_at DESC,id LIMIT ?"
        } else {
            " ORDER BY score DESC,id LIMIT ?"
        });
        args.push(i64::try_from(n)?.into());
        // The pinned engine rejects fts_match without a usable native index.
        // Propagate that error; an unavailable index is not an empty result.
        let mut hits = if recent {
            self.read(sql, args, None).await?
        } else {
            self.keyword_read(sql, args).await?
        };
        if let Some(best) = hits.first().and_then(|e| e.score) {
            for e in &mut hits {
                e.score = e.score.map(|v| {
                    if best > 0.0 {
                        (v / best).clamp(0.0, 1.0)
                    } else {
                        0.0
                    }
                });
            }
        }
        Ok(hits)
    }
    async fn list(
        &self,
        cat: Option<&MemoryCategory>,
        sid: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        let mut sql = format!(
            "SELECT {COLUMNS},NULL,superseded_by,{META} FROM shared WHERE superseded_by IS NULL"
        );
        let mut args = vec![];
        predicate(
            &mut sql,
            &mut args,
            "category=?",
            cat.map(ToString::to_string).as_deref(),
        );
        predicate(&mut sql, &mut args, "session_id=?", sid);
        sql.push_str(" ORDER BY updated_at DESC,id");
        self.read(sql, args, None).await
    }
    async fn export(&self, f: &ExportFilter) -> Result<Vec<MemoryEntry>> {
        let mut sql = format!("SELECT {COLUMNS},NULL,superseded_by,{META} FROM shared WHERE 1=1");
        let mut args = vec![];
        for (cond, val) in [
            (
                "category=?",
                f.category.as_ref().map(ToString::to_string).as_deref(),
            ),
            ("session_id=?", f.session_id.as_deref()),
            ("namespace=?", f.namespace.as_deref()),
        ] {
            predicate(&mut sql, &mut args, cond, val);
        }
        created_at_bounds(&mut sql, &mut args, f.since.as_deref(), f.until.as_deref());
        sql.push_str(" ORDER BY created_at,id");
        self.read(sql, args, None).await
    }
    async fn get(&self, key: &str) -> Result<Option<MemoryEntry>> {
        self.lookup(key, None).await
    }
    async fn get_for_agent(&self, key: &str, agent: &str) -> Result<Option<MemoryEntry>> {
        self.lookup(key, Some(agent)).await
    }
    async fn forget(&self, key: &str) -> Result<bool> {
        Ok(self
            .connection()
            .await?
            .execute("DELETE FROM shared WHERE key=?", [key])
            .await?
            > 0)
    }
    async fn forget_for_agent(&self, key: &str, agent: &str) -> Result<bool> {
        Ok(self
            .connection()
            .await?
            .execute("DELETE FROM shared WHERE key=? AND agent=?", [key, agent])
            .await?
            > 0)
    }
    async fn reindex(&self) -> Result<usize> {
        let search = self.search.as_ref().context("embedding repair requires a Turso store configured with a local embedding provider; no full-text index rebuild is supported")?;
        search.repair_missing(self).await
    }
    fn upserts_by_owner_and_key(&self) -> bool {
        true
    }
    async fn count_in_scope(
        &self,
        namespace: Option<&str>,
        category: Option<&MemoryCategory>,
    ) -> Result<u64> {
        let conn = self.connection().await?;
        let count = scope_count(&conn, namespace, category).await?;
        drop(conn);
        #[cfg(test)]
        quota_tests::after_count(namespace, category).await;
        Ok(count)
    }
    async fn count_for_principal(&self, s: &PrincipalScope) -> Result<usize> {
        let sql =
            format!("SELECT count(*) FROM private WHERE {PRIVATE_SCOPE} AND superseded_by IS NULL");
        Ok(self
            .connection()
            .await?
            .prepare(sql)
            .await?
            .query_row(scope_params(s))
            .await?
            .get::<i64>(0)?
            .try_into()?)
    }
    async fn purge_session_for_agent(&self, sid: &str, agent: &str) -> Result<usize> {
        Ok(self
            .connection()
            .await?
            .execute(
                "DELETE FROM shared WHERE session_id=? AND agent=?",
                [sid, agent],
            )
            .await?
            .try_into()?)
    }
    async fn count(&self) -> Result<usize> {
        let c = self.connection().await?;
        let mut stmt = c.prepare("SELECT COUNT(*) FROM shared").await?;
        Ok(stmt.query_row(()).await?.get::<i64>(0)?.try_into()?)
    }
    async fn count_agent(&self, alias: &str) -> Result<usize> {
        Ok(self
            .connection()
            .await?
            .prepare("SELECT count(*) FROM agents WHERE alias=?")
            .await?
            .query_row([alias])
            .await?
            .get::<i64>(0)?
            .try_into()?)
    }
    async fn export_agent(&self, alias: &str) -> Result<Vec<MemoryEntry>> {
        self.read(format!("SELECT {COLUMNS},NULL,superseded_by,{META} FROM shared WHERE agent=(SELECT id FROM agents WHERE alias=?) ORDER BY created_at,id"),vec![alias.into()],None).await
    }
    async fn purge_agent(&self, alias: &str) -> Result<usize> {
        Ok(self
            .connection()
            .await?
            .execute(
                "DELETE FROM shared WHERE agent=(SELECT id FROM agents WHERE alias=?)",
                [alias],
            )
            .await?
            .try_into()?)
    }
    async fn rename_agent(&self, from: &str, to: &str) -> Result<usize> {
        // One atomic update of the stable identity. The unique alias constraint
        // rejects a collision instead of merging two agents' rows.
        Ok(self
            .connection()
            .await?
            .execute("UPDATE agents SET alias=? WHERE alias=?", [to, from])
            .await?
            .try_into()?)
    }
    async fn health_check(&self) -> bool {
        self.count().await.is_ok()
    }
    async fn supersede_for_agent(
        &self,
        ids: &[String],
        replacement: &str,
        agent: &str,
    ) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut c = self.connection().await?;
        // Serialize the winner check with retirement, even in MVCC: two disjoint
        // updates could otherwise each retire the other's winner and form a cycle.
        let tx = c
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .await?;
        let mut rows = tx
            .query(
                "SELECT id FROM shared WHERE agent=?1 AND superseded_by IS NULL
                 AND (key=?2 OR id=?2)",
                [agent, replacement],
            )
            .await?;
        let winner: String = rows
            .next()
            .await?
            .context("expected one active replacement in the agent's shared memory")?
            .get(0)?;
        ensure!(
            rows.next().await?.is_none(),
            "ambiguous replacement in the agent's shared memory"
        );
        drop(rows);
        for id in ids {
            let changed = tx
                .execute(
                    "UPDATE shared SET superseded_by=?1 WHERE id=?2 AND agent=?3
                     AND id!=?1 AND superseded_by IS NULL",
                    [winner.as_str(), id.as_str(), agent],
                )
                .await?;
            ensure!(
                changed == 1,
                "expected a distinct active predecessor in the agent's shared memory"
            );
        }
        tx.commit().await?;
        Ok(())
    }
    async fn supersede(&self, ids: &[String], new_id: &str) -> Result<()> {
        let mut c = self.connection().await?;
        let tx = c.transaction().await?;
        for id in ids {
            tx.execute("UPDATE shared SET superseded_by=? WHERE id=?", [new_id, id])
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
    async fn store_for_principal(
        &self,
        s: &PrincipalScope,
        key: &str,
        content: &str,
        cat: MemoryCategory,
        sid: Option<&str>,
    ) -> Result<()> {
        let mut args = scope_params(s);
        let agent = self
            .ensure_agent_uuid(s.agent_alias.as_deref().unwrap_or("default"))
            .await?;
        args[1] = agent.as_str().into();
        args.extend([
            key.into(),
            content.into(),
            cat.to_string().into(),
            sid.into(),
            Uuid::new_v4().to_string().into(),
            chrono::Utc::now().to_rfc3339().into(),
        ]);
        // ID collisions are not ownership conflicts. Match only the scope's
        // specific partial unique index, never an unqualified ON CONFLICT.
        let target = if s.tenant_id.is_some() {
            "(owner,agent,namespace,tenant,key) WHERE tenant IS NOT NULL"
        } else {
            "(owner,agent,namespace,key) WHERE tenant IS NULL"
        };
        let sql = format!("INSERT INTO private(owner,agent,namespace,tenant,key,content,category,session_id,id,created_at,updated_at)
            VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?10) ON CONFLICT {target} DO UPDATE SET
            content=excluded.content,category=excluded.category,session_id=excluded.session_id,updated_at=excluded.updated_at
            WHERE private.superseded_by IS NULL");
        let mut c = self.connection().await?;
        let changed = if let Some(policy) = PolicyEnforcer::current_store() {
            let namespace = s.namespace.as_deref().unwrap_or("default");
            let tx =
                begin_limited_store(&mut c, &policy, &agent, Some(s), key, namespace, &cat).await?;
            let changed = tx.execute(sql, args).await?;
            tx.commit().await?;
            changed
        } else {
            c.execute(sql, args).await?
        };
        ensure!(
            changed == 1,
            "cannot overwrite a superseded memory; use a new key"
        );
        Ok(())
    }
    async fn recall_for_principal(
        &self,
        s: &PrincipalScope,
        q: &str,
        n: usize,
        sid: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        let f = ExportFilter {
            session_id: sid.map(Into::into),
            since: since.map(Into::into),
            until: until.map(Into::into),
            ..Default::default()
        };
        self.private_read(s, &f, None, Some(q), Some(n), false)
            .await
    }
    async fn get_for_principal(
        &self,
        s: &PrincipalScope,
        key: &str,
    ) -> Result<Option<MemoryEntry>> {
        Ok(self
            .private_read(s, &Default::default(), Some(key), None, Some(1), false)
            .await?
            .pop())
    }
    async fn list_for_principal(
        &self,
        s: &PrincipalScope,
        cat: Option<&MemoryCategory>,
        sid: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        let f = ExportFilter {
            category: cat.cloned(),
            session_id: sid.map(Into::into),
            ..Default::default()
        };
        self.private_read(s, &f, None, None, None, false).await
    }
    async fn export_for_principal(
        &self,
        s: &PrincipalScope,
        f: &ExportFilter,
    ) -> Result<Vec<MemoryEntry>> {
        self.private_read(s, f, None, None, None, true).await
    }
    async fn forget_for_principal(&self, s: &PrincipalScope, key: &str) -> Result<bool> {
        let mut args = scope_params(s);
        args.push(key.into());
        Ok(self
            .connection()
            .await?
            .execute(
                format!("DELETE FROM private WHERE {PRIVATE_SCOPE} AND key=?5"),
                args,
            )
            .await?
            > 0)
    }
}

#[cfg(test)]
mod quota_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "child of mvcc_recovers_only_acknowledged_writes_after_process_death"]
    async fn mvcc_crash_writer() -> Result<()> {
        use std::io::Read;
        let root = std::path::PathBuf::from(std::env::var_os("ZC_MVCC_TEST_DIR").expect("parent"));
        let store = root.join("scratch");
        std::fs::create_dir(&store)?; // Never open an existing store in the child.
        let db = TursoMemory::new(&store, TursoJournalMode::Mvcc);
        db.store("tree", "cedar", MemoryCategory::Core, None)
            .await?;
        db.store("flower", "lily", MemoryCategory::Core, None)
            .await?;
        let original = db.get("tree").await?.unwrap().id;
        let mut writer = db.connection().await?;
        let pending = writer
            .transaction_with_behavior(TransactionBehavior::Concurrent)
            .await?;
        assert_eq!(
            pending
                .execute("UPDATE shared SET content='birch' WHERE key='tree'", ())
                .await?,
            1
        );
        assert_eq!(
            pending
                .execute("DELETE FROM shared WHERE key='flower'", ())
                .await?,
            1
        );

        // A second writer commits *after* the first writer's uncommitted changes.
        db.store("bird", "kestrel", MemoryCategory::Core, None)
            .await?;
        let committed = db.get("bird").await?.unwrap().id;
        assert!(!pending.is_autocommit()?);
        std::fs::write(root.join("pending"), format!("{original}\n{committed}"))?;
        std::fs::rename(root.join("pending"), root.join("ack"))?;
        // The parent kills us here. EOF also releases the child if the parent exits.
        std::io::stdin().read_exact(&mut [0])?;
        anyhow::bail!("unexpected input from parent")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mvcc_recovers_only_acknowledged_writes_after_process_death() -> Result<()> {
        use std::{os::unix::process::ExitStatusExt, process::Stdio, time::Duration};
        use tokio::time::{sleep, timeout};
        let dir = tempfile::tempdir()?;
        let mut writer = tokio::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "turso::tests::mvcc_crash_writer", "--ignored"])
            .env("ZC_MVCC_TEST_DIR", dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let ack = dir.path().join("ack");
        timeout(Duration::from_secs(30), async {
            while !ack.try_exists()? {
                ensure!(
                    writer.try_wait()?.is_none(),
                    "writer exited before commit acknowledgement"
                );
                sleep(Duration::from_millis(10)).await;
            }
            writer.start_kill()?;
            assert_eq!(writer.wait().await?.signal(), Some(libc::SIGKILL));
            anyhow::Ok(())
        })
        .await??;

        let ids = std::fs::read_to_string(ack)?;
        let (original, committed) = ids.split_once('\n').unwrap();
        let db = TursoMemory::new(&dir.path().join("scratch"), TursoJournalMode::Mvcc);
        for (key, term) in [("tree", "cedar"), ("flower", "lily"), ("bird", "kestrel")] {
            let row = db.get(key).await?.expect("committed row");
            assert_eq!(row.content, term);
            let hits = db.recall(term, 2, None, None, None).await?;
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].id, row.id);
        }
        assert_eq!(db.get("tree").await?.unwrap().id, original);
        assert_eq!(db.get("bird").await?.unwrap().id, committed);
        assert!(db.recall("birch", 1, None, None, None).await?.is_empty());
        Ok(())
    }

    async fn keys(db: &TursoMemory, owner: &str, term: &str, room: &str) -> Result<Vec<String>> {
        Ok(db
            .recall_for_agents(&[owner], term, 1, Some(room), None, None)
            .await?
            .into_iter()
            .map(|row| row.key)
            .collect())
    }

    #[tokio::test]
    async fn warm_keyword_reader_rebinds_scope_and_observes_commits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = TursoMemory::new(dir.path(), TursoJournalMode::Mvcc);
        let alpha = db.ensure_agent_uuid("alpha").await?;
        let beta = db.ensure_agent_uuid("beta").await?;
        for (owner, key, room) in [(&alpha, "oak", "east"), (&beta, "elm", "west")] {
            db.store_with_agent(
                key,
                "cedar",
                MemoryCategory::Core,
                Some(room),
                None,
                None,
                Some(owner),
            )
            .await?;
        }
        assert_eq!(keys(&db, &alpha, "cedar", "east").await?, ["oak"]);
        assert_eq!(keys(&db, &beta, "cedar", "west").await?, ["elm"]);
        assert!(keys(&db, &alpha, "cedar", "west").await?.is_empty());

        // The warmed reader must take a fresh snapshot on each recall, not on each prepare.
        let mut writer = db.connection().await?;
        let tx = writer
            .transaction_with_behavior(TransactionBehavior::Concurrent)
            .await?;
        tx.execute("UPDATE shared SET content='birch' WHERE key='oak'", ())
            .await?;
        assert!(keys(&db, &alpha, "birch", "east").await?.is_empty());
        tx.commit().await?;
        assert_eq!(keys(&db, &alpha, "birch", "east").await?, ["oak"]);
        assert!(keys(&db, &alpha, "cedar", "east").await?.is_empty());
        assert!(db.forget_for_agent("oak", &alpha).await?);
        assert!(keys(&db, &alpha, "birch", "east").await?.is_empty());

        // Test both a known hit and a miss on independently warmed readers.
        for term in ["cedar", "absent"] {
            assert_eq!(keys(&db, &beta, "cedar", "west").await?, ["elm"]);
            assert!(db.idle_keyword.lock().is_some());
            writer.execute("DROP INDEX shared_fts", ()).await?;
            assert!(keys(&db, &beta, term, "west").await.is_err());
            assert!(db.idle_keyword.lock().is_none());
            writer
                .execute(
                    "CREATE INDEX shared_fts ON shared USING fts(key,content)",
                    (),
                )
                .await?;
        }
        assert_eq!(keys(&db, &beta, "cedar", "west").await?, ["elm"]);
        Ok(())
    }
}
