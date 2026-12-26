//! Knowledge graph for capturing, organizing, and reusing expertise.
//!
//! Every read and write goes through a [`KnowledgeScope`]: rows are stamped
//! with the writing agent's alias and reads are filtered to rows the scope
//! may see. Rows with no owner (`owner_agent IS NULL`) predate attribution
//! and remain hidden until startup can assign them to one explicit owner.

use anyhow::Context;
use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use uuid::Uuid;
use zeroclaw_config::live::{LiveConfigHandle, LiveConfigReadGuard};

// ── Domain types ────────────────────────────────────────────────

macro_rules! knowledge_enum {
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            $($variant:ident => $value:literal),+ $(,)?
        }
        error = $error_label:literal
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];
            pub const SCHEMA_VALUES: &'static [&'static str] = &[$($value),+];

            pub fn as_str(&self) -> &'static str {
                match self {
                    $(Self::$variant => $value),+
                }
            }

            pub fn schema_values() -> &'static [&'static str] {
                Self::SCHEMA_VALUES
            }

            pub fn parse(s: &str) -> anyhow::Result<Self> {
                match s {
                    $($value => Ok(Self::$variant),)+
                    other => anyhow::bail!(
                        "unknown {}: {other}",
                        $error_label
                    ),
                }
            }
        }
    };
}

knowledge_enum! {
    /// The kind of knowledge captured in a node.
    pub enum NodeType {
        Pattern => "pattern",
        Decision => "decision",
        Lesson => "lesson",
        Expert => "expert",
        Technology => "technology",
        Client => "client",
        Contact => "contact",
        Interaction => "interaction",
    }
    error = "node type"
}

knowledge_enum! {
    /// Directed relationship between two knowledge nodes.
    pub enum Relation {
        Uses => "uses",
        Replaces => "replaces",
        Extends => "extends",
        AuthoredBy => "authored_by",
        AppliesTo => "applies_to",
        ManagesClient => "manages_client",
        ContactOf => "contact_of",
        InteractedWith => "interacted_with",
    }
    error = "relation"
}

/// A node in the knowledge graph.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnowledgeNode {
    pub id: String,
    pub node_type: NodeType,
    pub title: String,
    pub content: String,
    pub tags: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub source_project: Option<String>,
    /// Alias of the agent that captured this node. `None` marks rows
    /// created before attribution existed (or by the unrestricted
    /// maintenance scope); agent-scoped reads never expose those rows.
    pub owner_agent: Option<String>,
}

/// A directed edge in the knowledge graph.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnowledgeEdge {
    pub from_id: String,
    pub to_id: String,
    pub relation: Relation,
}

/// Counts returned by the canonical owner purge.
///
/// Relationships owned by another agent can still point at a node owned by
/// the deleted agent. They must be removed with that endpoint, but are counted
/// separately so the lifecycle archive and operator-facing report do not hide
/// the cross-owner data loss behind SQLite's foreign-key cascade.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeOwnerPurgeReport {
    pub owned_nodes: usize,
    pub owned_edges: usize,
    pub affected_foreign_edges: usize,
}

impl KnowledgeOwnerPurgeReport {
    pub fn total(self) -> usize {
        self.owned_nodes + self.owned_edges + self.affected_foreign_edges
    }
}

/// A search result with relevance score.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub node: KnowledgeNode,
    pub score: f64,
}

/// Summary statistics for the knowledge graph.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphStats {
    pub total_nodes: usize,
    pub total_edges: usize,
    pub nodes_by_type: HashMap<String, usize>,
    pub top_tags: Vec<(String, usize)>,
}

// ── Scoping ─────────────────────────────────────────────────────

/// Trusted caller identity for knowledge graph operations.
///
/// Caller identity is bound by the runtime, never by tool arguments. Live
/// registration retains the canonical config handle; every storage effect
/// resolves its current grants after the SQLite wait. Lock order is graph
/// connection, SQLite transaction, then live config read. The config guard
/// never crosses an await. Static scopes serve one-shot and maintenance callers.
#[derive(Clone)]
pub enum KnowledgeScope {
    /// Operations run as one configured agent. Reads see rows owned by
    /// that agent and rows owned by any alias in the read allowlist.
    /// Writes are stamped with the alias.
    Agent {
        alias: String,
        /// Aliases whose rows this scope may additionally read
        /// (`workspace.read_knowledge_from`). Read-only widening: it
        /// never grants writes on the sibling's behalf.
        read_from: Vec<String>,
    },
    /// Maintenance scope: reads see every row; writes carry no owner.
    /// Not wired to any agent-facing tool; intended for migrations and
    /// tests. Unowned rows are fail-closed to every agent scope.
    Unrestricted,
    /// Trusted identity plus the canonical live policy handle. No grants are
    /// retained here: storage resolves them after acquiring its transaction.
    LiveAgent {
        alias: String,
        config: LiveConfigHandle,
    },
}

// Manual: the live handle exposes config contents, which a scope's debug
// output must not print. The trusted alias is the only identity it carries.
impl std::fmt::Debug for KnowledgeScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Agent { alias, read_from } => f
                .debug_struct("Agent")
                .field("alias", alias)
                .field("read_from", read_from)
                .finish(),
            Self::Unrestricted => f.write_str("Unrestricted"),
            Self::LiveAgent { alias, .. } => f
                .debug_struct("LiveAgent")
                .field("alias", alias)
                .finish_non_exhaustive(),
        }
    }
}

struct ResolvedKnowledgeScope<'a> {
    scope: std::borrow::Cow<'a, KnowledgeScope>,
    // Keeps authorization coherent through the synchronous storage effect.
    _config_guard: Option<LiveConfigReadGuard<'a>>,
}

impl std::ops::Deref for ResolvedKnowledgeScope<'_> {
    type Target = KnowledgeScope;
    fn deref(&self) -> &Self::Target {
        &self.scope
    }
}

impl KnowledgeScope {
    pub fn live_agent(alias: impl Into<String>, config: LiveConfigHandle) -> Self {
        Self::LiveAgent {
            alias: alias.into(),
            config,
        }
    }

    fn resolve(&self) -> anyhow::Result<ResolvedKnowledgeScope<'_>> {
        if let Self::LiveAgent { alias, config } = self {
            let guard = config.read();
            anyhow::ensure!(guard.knowledge.enabled, "knowledge is disabled");
            let agent = guard
                .agents
                .get(alias.as_str())
                .filter(|agent| agent.enabled)
                .context("knowledge caller is absent or disabled")?;
            let scope = Self::for_agent(
                alias.clone(),
                agent
                    .workspace
                    .read_knowledge_from
                    .iter()
                    .filter(|target| guard.agents.contains_key(target.as_str()))
                    .map(|target| target.as_str().to_string()),
            );
            Ok(ResolvedKnowledgeScope {
                scope: std::borrow::Cow::Owned(scope),
                _config_guard: Some(guard),
            })
        } else {
            Ok(ResolvedKnowledgeScope {
                scope: std::borrow::Cow::Borrowed(self),
                _config_guard: None,
            })
        }
    }

    pub fn for_agent(
        alias: impl Into<String>,
        read_from: impl IntoIterator<Item = String>,
    ) -> Self {
        Self::Agent {
            alias: alias.into(),
            read_from: read_from.into_iter().collect(),
        }
    }

    pub fn unrestricted() -> Self {
        Self::Unrestricted
    }

    /// Owner stamped on writes made through this scope.
    fn write_owner(&self) -> Option<&str> {
        match self {
            Self::Agent { alias, .. } | Self::LiveAgent { alias, .. } => Some(alias.as_str()),
            Self::Unrestricted => None,
        }
    }

    /// Owner aliases this scope may read, in deterministic order and
    /// without duplicates or empty entries. `None` means unrestricted.
    fn visible_owners(&self) -> Option<Vec<&str>> {
        match self {
            Self::Unrestricted => None,
            Self::LiveAgent { .. } => Some(Vec::new()),
            Self::Agent { alias, read_from } => {
                let mut owners: Vec<&str> = Vec::with_capacity(1 + read_from.len());
                for candidate in
                    std::iter::once(alias.as_str()).chain(read_from.iter().map(String::as_str))
                {
                    if !candidate.is_empty() && !owners.contains(&candidate) {
                        owners.push(candidate);
                    }
                }
                Some(owners)
            }
        }
    }

    /// SQL predicate limiting `column` (an `owner_agent` column) to rows
    /// this scope may see, with positional parameters starting at
    /// `first_param`. Returns the predicate text and the parameter
    /// values to bind at those positions. Callers that apply the
    /// predicate to several columns in one statement reuse the same
    /// `first_param` so the values are bound once.
    fn visibility_sql(&self, column: &str, first_param: usize) -> (String, Vec<&str>) {
        match self.visible_owners() {
            None => ("1=1".to_string(), Vec::new()),
            Some(owners) if owners.is_empty() => ("0=1".to_string(), owners),
            Some(owners) => {
                let placeholders: Vec<String> = (0..owners.len())
                    .map(|i| format!("?{}", first_param + i))
                    .collect();
                (format!("{column} IN ({})", placeholders.join(", ")), owners)
            }
        }
    }
}

// ── Knowledge graph ─────────────────────────────────────────────

/// SQLite-backed knowledge graph.
pub struct KnowledgeGraph {
    conn: Mutex<Connection>,
    node_limit: NodeLimit,
}

enum NodeLimit {
    Fixed(usize),
    Published {
        opened_path: PathBuf,
        config: LiveConfigHandle,
    },
}

impl KnowledgeGraph {
    /// Open (or create) a knowledge graph database at the given path.
    ///
    /// Databases created before owner attribution existed are migrated
    /// in place: nodes gain a nullable `owner_agent` column and the
    /// edges table is rebuilt with `owner_agent` in its primary key.
    /// Pre-existing rows keep `NULL` owners until
    /// [`Self::prepare_legacy_ownership`] assigns them.
    pub fn new(db_path: &Path, max_nodes: usize) -> anyhow::Result<Self> {
        Self::new_with_live_config(db_path, max_nodes, None)
    }

    /// Bind a retained graph to the installation's published node limit.
    /// Without a live handle, preserve the constructor's fixed limit.
    pub fn new_with_live_config(
        db_path: &Path,
        max_nodes: usize,
        live: Option<LiveConfigHandle>,
    ) -> anyhow::Result<Self> {
        if let Some(handle) = &live {
            anyhow::ensure!(
                handle.read_recursive().knowledge.resolved_db_path() == db_path,
                "knowledge database path changed, reload before opening the graph"
            );
        }
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let mut conn =
            Connection::open(db_path).context("failed to open knowledge graph database")?;

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous  = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )?;

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS nodes (
                id TEXT PRIMARY KEY,
                node_type TEXT NOT NULL,
                title TEXT NOT NULL,
                content TEXT NOT NULL,
                tags TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                source_project TEXT,
                owner_agent TEXT
            );

            CREATE TABLE IF NOT EXISTS edges (
                from_id TEXT NOT NULL,
                to_id TEXT NOT NULL,
                relation TEXT NOT NULL,
                owner_agent TEXT,
                PRIMARY KEY (from_id, to_id, relation, owner_agent),
                FOREIGN KEY (from_id) REFERENCES nodes(id) ON DELETE CASCADE,
                FOREIGN KEY (to_id) REFERENCES nodes(id) ON DELETE CASCADE
            );

            CREATE VIRTUAL TABLE IF NOT EXISTS nodes_fts USING fts5(
                title, content, tags, content='nodes', content_rowid='rowid'
            );

            CREATE TRIGGER IF NOT EXISTS nodes_ai AFTER INSERT ON nodes BEGIN
                INSERT INTO nodes_fts(rowid, title, content, tags)
                VALUES (new.rowid, new.title, new.content, new.tags);
            END;

            CREATE TRIGGER IF NOT EXISTS nodes_ad AFTER DELETE ON nodes BEGIN
                INSERT INTO nodes_fts(nodes_fts, rowid, title, content, tags)
                VALUES ('delete', old.rowid, old.title, old.content, old.tags);
            END;

            CREATE TRIGGER IF NOT EXISTS nodes_au AFTER UPDATE ON nodes BEGIN
                INSERT INTO nodes_fts(nodes_fts, rowid, title, content, tags)
                VALUES ('delete', old.rowid, old.title, old.content, old.tags);
                INSERT INTO nodes_fts(rowid, title, content, tags)
                VALUES (new.rowid, new.title, new.content, new.tags);
            END;",
        )?;

        Self::migrate_owner_attribution(&mut conn)?;
        Self::migrate_edge_generations(&mut conn)?;

        // Indexes are created after the migration so the owner columns
        // exist on legacy databases, and so the edges indexes dropped by
        // the edges-table rebuild are recreated.
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_nodes_type ON nodes(node_type);
             CREATE INDEX IF NOT EXISTS idx_nodes_source ON nodes(source_project);
             CREATE INDEX IF NOT EXISTS idx_nodes_owner ON nodes(owner_agent);
             CREATE INDEX IF NOT EXISTS idx_edges_from ON edges(from_id);
             CREATE INDEX IF NOT EXISTS idx_edges_to ON edges(to_id);
             CREATE INDEX IF NOT EXISTS idx_edges_owner ON edges(owner_agent);",
        )?;

        // SQLite permits duplicate NULL values in a composite primary key.
        // Old binaries omit `owner_agent`, so preserve their historical
        // `INSERT OR IGNORE` idempotency across downgrade by enforcing the
        // legacy three-column identity when the owner is NULL.
        conn.execute_batch(
            "DELETE FROM edges
             WHERE owner_agent IS NULL
               AND rowid NOT IN (
                   SELECT MIN(rowid) FROM edges
                   WHERE owner_agent IS NULL
                   GROUP BY from_id, to_id, relation
               );
             CREATE UNIQUE INDEX IF NOT EXISTS idx_edges_owner_identity
                 ON edges(from_id, to_id, relation, COALESCE(owner_agent, ''));",
        )?;

        Ok(Self {
            conn: Mutex::new(conn),
            node_limit: match live {
                Some(config) => NodeLimit::Published {
                    opened_path: db_path.to_owned(),
                    config,
                },
                None => NodeLimit::Fixed(max_nodes),
            },
        })
    }

    /// Resolve unattributed pre-upgrade rows before exposing an agent tool.
    ///
    /// `owner` is derived by the runtime from the canonical config: either the
    /// sole enabled agent or the operator's explicit legacy-owner mapping. If
    /// legacy rows exist and no owner can be established, initialization fails
    /// closed so a multi-agent install cannot observe ambiguous historical
    /// knowledge.
    pub fn prepare_legacy_ownership(&self, owner: Option<&str>) -> anyhow::Result<usize> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("failed to begin legacy knowledge ownership assignment")?;
        let unowned_nodes: usize = tx.query_row(
            "SELECT COUNT(*) FROM nodes WHERE owner_agent IS NULL",
            [],
            |row| row.get(0),
        )?;
        let unowned_edges: usize = tx.query_row(
            "SELECT COUNT(*) FROM edges WHERE owner_agent IS NULL",
            [],
            |row| row.get(0),
        )?;
        let unowned = unowned_nodes + unowned_edges;
        if unowned == 0 {
            tx.commit()?;
            return Ok(0);
        }

        let owner = owner
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                anyhow::Error::msg(format!(
                    "knowledge graph contains {unowned} unattributed legacy row(s); set knowledge.legacy_owner_agent to an enabled agent before enabling the tool in a multi-agent install"
                ))
            })?;

        // A partially attributed database can already contain the target
        // owner's copy of an edge. Keep that attributed row and remove the
        // unowned duplicate before assigning the remaining legacy edges.
        tx.execute(
            "DELETE FROM edges AS legacy
             WHERE legacy.owner_agent IS NULL
               AND EXISTS (
                   SELECT 1 FROM edges AS owned
                   WHERE owned.from_id = legacy.from_id
                     AND owned.to_id = legacy.to_id
                     AND owned.relation = legacy.relation
                     AND owned.owner_agent = ?1
               )",
            params![owner],
        )?;
        let nodes = tx.execute(
            "UPDATE nodes SET owner_agent = ?1 WHERE owner_agent IS NULL",
            params![owner],
        )?;
        let edges = tx.execute(
            "UPDATE edges SET owner_agent = ?1 WHERE owner_agent IS NULL",
            params![owner],
        )?;
        tx.commit()
            .context("failed to commit legacy knowledge ownership assignment")?;
        Ok(nodes + edges)
    }

    /// Count graph rows durably owned by one agent alias.
    pub fn count_owner(&self, alias: &str) -> anyhow::Result<usize> {
        let conn = self.conn.lock();
        let nodes: usize = conn.query_row(
            "SELECT COUNT(*) FROM nodes WHERE owner_agent = ?1",
            params![alias],
            |row| row.get(0),
        )?;
        let edges: usize = conn.query_row(
            "SELECT COUNT(*) FROM edges WHERE owner_agent = ?1",
            params![alias],
            |row| row.get(0),
        )?;
        Ok(nodes + edges)
    }

    /// Re-point all graph ownership during the canonical agent rename cascade.
    pub fn rename_owner(&self, from: &str, to: &str) -> anyhow::Result<usize> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("failed to begin knowledge ownership rename")?;
        tx.execute(
            "DELETE FROM edges AS old
             WHERE old.owner_agent = ?1
               AND EXISTS (
                   SELECT 1 FROM edges AS new
                   WHERE new.from_id = old.from_id
                     AND new.to_id = old.to_id
                     AND new.relation = old.relation
                     AND new.owner_agent = ?2
               )",
            params![from, to],
        )?;
        let nodes = tx.execute(
            "UPDATE nodes SET owner_agent = ?2 WHERE owner_agent = ?1",
            params![from, to],
        )?;
        let edges = tx.execute(
            "UPDATE edges SET owner_agent = ?2 WHERE owner_agent = ?1",
            params![from, to],
        )?;
        tx.commit()
            .context("failed to commit knowledge ownership rename")?;
        Ok(nodes + edges)
    }

    /// Capture lifecycle evidence without initializing or modifying a store.
    /// Config mutation callers may serialize this read with alias changes; a
    /// busy database refuses immediately instead of introducing a config to
    /// SQLite-writer wait opposite the live tool's SQLite to config order.
    pub fn export_existing_owner(db_path: &Path, alias: &str) -> anyhow::Result<serde_json::Value> {
        let mut conn =
            Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(std::time::Duration::ZERO)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        Self::export_owner_from(&tx, alias)
    }

    /// Export the rows owned by an agent for the deletion archive.
    pub fn export_owner(&self, alias: &str) -> anyhow::Result<serde_json::Value> {
        let conn = self.conn.lock();
        Self::export_owner_from(&conn, alias)
    }

    fn export_owner_from(conn: &Connection, alias: &str) -> anyhow::Result<serde_json::Value> {
        let mut node_stmt = conn.prepare(
            "SELECT id, node_type, title, content, tags, created_at, updated_at, source_project, owner_agent
             FROM nodes WHERE owner_agent = ?1 ORDER BY id",
        )?;
        let mut node_rows = node_stmt.query(params![alias])?;
        let mut nodes = Vec::new();
        while let Some(row) = node_rows.next()? {
            nodes.push(row_to_node(row)?);
        }
        let mut edge_stmt = conn.prepare(
            "SELECT from_id, to_id, relation FROM edges
             WHERE owner_agent = ?1 ORDER BY from_id, to_id, relation",
        )?;
        let edges = edge_stmt
            .query_map(params![alias], |row| {
                let relation: String = row.get(2)?;
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, relation))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut foreign_edge_stmt = conn.prepare(
            "SELECT edge.from_id, edge.to_id, edge.relation, edge.owner_agent
             FROM edges AS edge
             WHERE edge.owner_agent IS NOT ?1
               AND (
                   edge.from_id IN (SELECT id FROM nodes WHERE owner_agent = ?1)
                   OR edge.to_id IN (SELECT id FROM nodes WHERE owner_agent = ?1)
               )
             ORDER BY edge.from_id, edge.to_id, edge.relation, edge.owner_agent",
        )?;
        let affected_foreign_edges = foreign_edge_stmt
            .query_map(params![alias], |row| {
                Ok(serde_json::json!({
                    "from_id": row.get::<_, String>(0)?,
                    "to_id": row.get::<_, String>(1)?,
                    "relation": row.get::<_, String>(2)?,
                    "owner_agent": row.get::<_, Option<String>>(3)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        // Include insertion identities for both owned and incident foreign
        // edges. An identical tuple recreated by a later alias incarnation
        // must not satisfy an older retirement snapshot.
        let mut generation_stmt = conn.prepare(
            "SELECT from_id, to_id, relation, owner_agent, generation FROM edges
             WHERE owner_agent = ?1
                OR from_id IN (SELECT id FROM nodes WHERE owner_agent = ?1)
                OR to_id IN (SELECT id FROM nodes WHERE owner_agent = ?1)
             ORDER BY from_id, to_id, relation, owner_agent, generation",
        )?;
        let edge_generations = generation_stmt
            .query_map(params![alias], |row| {
                Ok(serde_json::json!({
                    "from_id": row.get::<_, String>(0)?,
                    "to_id": row.get::<_, String>(1)?,
                    "relation": row.get::<_, String>(2)?,
                    "owner_agent": row.get::<_, Option<String>>(3)?,
                    "generation": row.get::<_, String>(4)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(serde_json::json!({
            "nodes": nodes,
            "edges": edges,
            "affected_foreign_edges": affected_foreign_edges,
            "edge_generations": edge_generations,
        }))
    }

    /// Remove graph rows owned by an agent during the canonical delete cascade,
    /// explicitly accounting for foreign-owned edges that lose an endpoint.
    pub fn purge_owner_with_report(
        &self,
        alias: &str,
    ) -> anyhow::Result<KnowledgeOwnerPurgeReport> {
        let snapshot = self.export_owner(alias)?;
        self.purge_archived_owner(alias, &snapshot)
    }

    /// Purge only the exact set already made durable by the caller. Changes to
    /// nodes or incident edges leave all rows as retryable residue, including
    /// changes made through another SQLite connection or a recreated alias.
    pub fn purge_archived_owner(
        &self,
        alias: &str,
        archived: &serde_json::Value,
    ) -> anyhow::Result<KnowledgeOwnerPurgeReport> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("failed to begin knowledge ownership purge")?;
        anyhow::ensure!(
            Self::export_owner_from(&tx, alias)? == *archived,
            "knowledge changed after retirement snapshot; rows retained for retry"
        );
        let owned_nodes: usize = tx.query_row(
            "SELECT COUNT(*) FROM nodes WHERE owner_agent = ?1",
            params![alias],
            |row| row.get(0),
        )?;
        let owned_edges: usize = tx.query_row(
            "SELECT COUNT(*) FROM edges WHERE owner_agent = ?1",
            params![alias],
            |row| row.get(0),
        )?;
        let affected_foreign_edges: usize = tx.query_row(
            "SELECT COUNT(*)
             FROM edges AS edge
             WHERE edge.owner_agent IS NOT ?1
               AND (
                   edge.from_id IN (SELECT id FROM nodes WHERE owner_agent = ?1)
                   OR edge.to_id IN (SELECT id FROM nodes WHERE owner_agent = ?1)
               )",
            params![alias],
            |row| row.get(0),
        )?;
        let deleted_edges = tx.execute(
            "DELETE FROM edges
             WHERE owner_agent = ?1
                OR from_id IN (SELECT id FROM nodes WHERE owner_agent = ?1)
                OR to_id IN (SELECT id FROM nodes WHERE owner_agent = ?1)",
            params![alias],
        )?;
        let deleted_nodes =
            tx.execute("DELETE FROM nodes WHERE owner_agent = ?1", params![alias])?;
        anyhow::ensure!(
            deleted_edges == owned_edges + affected_foreign_edges,
            "knowledge ownership purge edge count changed during transaction: expected {}, removed {deleted_edges}",
            owned_edges + affected_foreign_edges,
        );
        anyhow::ensure!(
            deleted_nodes == owned_nodes,
            "knowledge ownership purge node count changed during transaction: expected {owned_nodes}, removed {deleted_nodes}",
        );
        tx.commit()
            .context("failed to commit knowledge ownership purge")?;
        Ok(KnowledgeOwnerPurgeReport {
            owned_nodes,
            owned_edges,
            affected_foreign_edges,
        })
    }

    /// Remove all graph rows affected by deleting an owner and return the total.
    pub fn purge_owner(&self, alias: &str) -> anyhow::Result<usize> {
        self.purge_owner_with_report(alias)
            .map(KnowledgeOwnerPurgeReport::total)
    }

    /// Bring a pre-attribution database up to the owned schema. Runs in
    /// one immediate transaction and re-checks under the write lock so
    /// concurrent per-agent connections cannot double-apply it.
    fn migrate_owner_attribution(conn: &mut Connection) -> anyhow::Result<()> {
        if Self::table_has_column(conn, "nodes", "owner_agent")?
            && Self::table_has_column(conn, "edges", "owner_agent")?
        {
            return Ok(());
        }

        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("failed to begin knowledge graph attribution migration")?;

        if !Self::table_has_column(&tx, "nodes", "owner_agent")? {
            tx.execute_batch("ALTER TABLE nodes ADD COLUMN owner_agent TEXT")?;
        }

        if !Self::table_has_column(&tx, "edges", "owner_agent")? {
            // The primary key changes, so the table is rebuilt. Existing
            // Edges keep NULL owners until startup assigns the legacy graph.
            tx.execute_batch(
                "CREATE TABLE edges_owner_migration (
                    from_id TEXT NOT NULL,
                    to_id TEXT NOT NULL,
                    relation TEXT NOT NULL,
                    owner_agent TEXT,
                    PRIMARY KEY (from_id, to_id, relation, owner_agent),
                    FOREIGN KEY (from_id) REFERENCES nodes(id) ON DELETE CASCADE,
                    FOREIGN KEY (to_id) REFERENCES nodes(id) ON DELETE CASCADE
                );
                INSERT INTO edges_owner_migration (from_id, to_id, relation, owner_agent)
                    SELECT from_id, to_id, relation, NULL FROM edges;
                DROP TABLE edges;
                ALTER TABLE edges_owner_migration RENAME TO edges;",
            )?;
        }

        tx.commit()
            .context("failed to commit knowledge graph attribution migration")?;
        Ok(())
    }

    // Edge tuples intentionally deduplicate relations, but do not identify an
    // insertion across delete/recreate. SQLite creates this durable identity;
    // the trigger also covers older clients that insert only the tuple fields.
    fn migrate_edge_generations(conn: &mut Connection) -> anyhow::Result<()> {
        if Self::table_has_column(conn, "edges", "generation")? {
            return Ok(());
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !Self::table_has_column(&tx, "edges", "generation")? {
            tx.execute_batch(
                "ALTER TABLE edges ADD COLUMN generation TEXT NOT NULL DEFAULT '';
                 UPDATE edges SET generation = lower(hex(randomblob(16)));
                 CREATE TRIGGER edges_insertion_generation AFTER INSERT ON edges
                 WHEN NEW.generation = '' BEGIN
                     UPDATE edges SET generation = lower(hex(randomblob(16)))
                     WHERE rowid = NEW.rowid;
                 END;",
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn table_has_column(
        conn: &Connection,
        table: &'static str,
        column: &str,
    ) -> anyhow::Result<bool> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(1)?;
            if name == column {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Add a node to the graph. Returns the generated node id.
    pub fn add_node(
        &self,
        scope: &KnowledgeScope,
        node_type: NodeType,
        title: &str,
        content: &str,
        tags: &[String],
        source_project: Option<&str>,
    ) -> anyhow::Result<String> {
        // Reject tags containing commas since comma is the separator in storage.
        for tag in tags {
            if tag.contains(',') {
                anyhow::bail!(
                    "tag '{}' contains a comma, which is used as the tag separator",
                    tag
                );
            }
        }

        let id = Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        let tags_str = tags.join(",");

        let mut conn = self.conn.lock();
        // The cap is a global disk budget shared by every agent connection to
        // the one store. BEGIN IMMEDIATE serializes the count with the insert,
        // preventing two connections from both admitting the last slot.
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("failed to begin atomic knowledge node admission")?;
        // Sample the quota after securing the writer slot. Release the config
        // guard before counting rows and reject a changed database path.
        let max_nodes = match &self.node_limit {
            NodeLimit::Fixed(limit) => *limit,
            NodeLimit::Published {
                opened_path,
                config,
            } => {
                let current = config.read_recursive();
                anyhow::ensure!(
                    current.knowledge.resolved_db_path() == *opened_path,
                    "knowledge database path changed, reload the graph before adding nodes"
                );
                current.knowledge.max_nodes
            }
        };
        let resolved_scope = scope.resolve()?;
        let scope = &*resolved_scope;
        let count: usize = tx.query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get(0))?;
        if count >= max_nodes {
            anyhow::bail!("knowledge graph node limit reached ({count}/{max_nodes})");
        }

        tx.execute(
            "INSERT INTO nodes (id, node_type, title, content, tags, created_at, updated_at, source_project, owner_agent)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                id,
                node_type.as_str(),
                title,
                content,
                tags_str,
                now,
                now,
                source_project,
                scope.write_owner(),
            ],
        )?;
        tx.commit()
            .context("failed to commit knowledge node admission")?;

        Ok(id)
    }

    fn node_is_visible(
        conn: &Connection,
        scope: &KnowledgeScope,
        node_id: &str,
    ) -> anyhow::Result<bool> {
        let (visibility, owners) = scope.visibility_sql("owner_agent", 2);
        let sql = format!("SELECT COUNT(*) FROM nodes WHERE id = ?1 AND {visibility}");
        let mut sql_params: Vec<&dyn rusqlite::ToSql> = vec![&node_id];
        sql_params.extend(owners.iter().map(|owner| owner as &dyn rusqlite::ToSql));
        let count: usize = conn.query_row(&sql, &sql_params[..], |row| row.get(0))?;
        Ok(count > 0)
    }

    /// Add a directed edge between two nodes the scope can see. The edge
    /// is stamped with the scope's identity, so it is visible only to
    /// scopes that may read the writer's rows. Adding an edge identical
    /// to one the caller already owns is a no-op; a shared-in edge never
    /// suppresses the caller's own durable write.
    pub fn add_edge(
        &self,
        scope: &KnowledgeScope,
        from_id: &str,
        to_id: &str,
        relation: Relation,
    ) -> anyhow::Result<()> {
        let mut connection = self.conn.lock();
        let conn = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Establish the SQLite snapshot before resolving policy; a busy store
        // must not park an operation while it retains an old permission.
        conn.query_row("SELECT COUNT(*) FROM sqlite_schema", [], |row| {
            row.get::<_, usize>(0)
        })?;
        let resolved_scope = scope.resolve()?;
        let scope = &*resolved_scope;

        // Both endpoints must exist and be visible to the caller. An
        // invisible node is reported exactly like a missing one so the
        // error is not an existence oracle for foreign rows.
        if !Self::node_is_visible(&conn, scope, from_id)? {
            anyhow::bail!("source node not found: {from_id}");
        }
        if !Self::node_is_visible(&conn, scope, to_id)? {
            anyhow::bail!("target node not found: {to_id}");
        }

        let relation_str = relation.as_str();
        let existing: usize = if let Some(owner) = scope.write_owner() {
            conn.query_row(
                "SELECT COUNT(*) FROM edges
                 WHERE from_id = ?1 AND to_id = ?2 AND relation = ?3 AND owner_agent = ?4",
                params![from_id, to_id, relation_str, owner],
                |row| row.get(0),
            )?
        } else {
            conn.query_row(
                "SELECT COUNT(*) FROM edges
                 WHERE from_id = ?1 AND to_id = ?2 AND relation = ?3 AND owner_agent IS NULL",
                params![from_id, to_id, relation_str],
                |row| row.get(0),
            )?
        };
        if existing > 0 {
            return Ok(());
        }

        conn.execute(
            "INSERT OR IGNORE INTO edges (from_id, to_id, relation, owner_agent) VALUES (?1, ?2, ?3, ?4)",
            params![from_id, to_id, relation.as_str(), scope.write_owner()],
        )?;

        conn.commit()?;
        Ok(())
    }

    /// Retrieve a node by id. Nodes outside the scope read as absent.
    pub fn get_node(
        &self,
        scope: &KnowledgeScope,
        id: &str,
    ) -> anyhow::Result<Option<KnowledgeNode>> {
        let mut connection = self.conn.lock();
        let conn = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        // Establish the SQLite snapshot before resolving policy; a busy store
        // must not park an operation while it retains an old permission.
        conn.query_row("SELECT COUNT(*) FROM sqlite_schema", [], |row| {
            row.get::<_, usize>(0)
        })?;
        let resolved_scope = scope.resolve()?;
        let scope = &*resolved_scope;
        let (vis, vis_params) = scope.visibility_sql("owner_agent", 2);
        let sql = format!(
            "SELECT id, node_type, title, content, tags, created_at, updated_at, source_project, owner_agent
             FROM nodes WHERE id = ?1 AND {vis}"
        );
        let mut stmt = conn.prepare(&sql)?;

        let mut sql_params: Vec<&dyn rusqlite::ToSql> = vec![&id];
        sql_params.extend(vis_params.iter().map(|owner| owner as &dyn rusqlite::ToSql));
        let mut rows = stmt.query(&sql_params[..])?;
        match rows.next()? {
            Some(row) => Ok(Some(row_to_node(row)?)),
            None => Ok(None),
        }
    }

    /// Query nodes by tags (all listed tags must be present).
    pub fn query_by_tags(
        &self,
        scope: &KnowledgeScope,
        tags: &[String],
    ) -> anyhow::Result<Vec<KnowledgeNode>> {
        let mut connection = self.conn.lock();
        let conn = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        // Establish the SQLite snapshot before resolving policy; a busy store
        // must not park an operation while it retains an old permission.
        conn.query_row("SELECT COUNT(*) FROM sqlite_schema", [], |row| {
            row.get::<_, usize>(0)
        })?;
        let resolved_scope = scope.resolve()?;
        let scope = &*resolved_scope;
        let (vis, vis_params) = scope.visibility_sql("owner_agent", 1);
        let sql = format!(
            "SELECT id, node_type, title, content, tags, created_at, updated_at, source_project, owner_agent
             FROM nodes WHERE {vis} ORDER BY updated_at DESC"
        );
        let mut stmt = conn.prepare(&sql)?;

        let sql_params: Vec<&dyn rusqlite::ToSql> = vis_params
            .iter()
            .map(|owner| owner as &dyn rusqlite::ToSql)
            .collect();
        let mut results = Vec::new();
        let mut rows = stmt.query(&sql_params[..])?;
        while let Some(row) = rows.next()? {
            let node = row_to_node(row)?;
            if tags.iter().all(|t| node.tags.contains(t)) {
                results.push(node);
            }
        }
        Ok(results)
    }

    /// Full-text search across node titles, content, and tags.
    pub fn query_by_similarity(
        &self,
        scope: &KnowledgeScope,
        query: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<SearchResult>> {
        self.query_by_similarity_filtered(scope, query, limit, None, None, &[])
    }

    /// Return up to `limit` ranked matches satisfying the project, type and all tags.
    pub fn query_by_similarity_filtered(
        &self,
        scope: &KnowledgeScope,
        query: &str,
        limit: usize,
        node_type: Option<&NodeType>,
        project: Option<&str>,
        tags: &[String],
    ) -> anyhow::Result<Vec<SearchResult>> {
        let mut connection = self.conn.lock();
        let conn = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        // Establish the SQLite snapshot before resolving policy; a busy store
        // must not park an operation while it retains an old permission.
        conn.query_row("SELECT COUNT(*) FROM sqlite_schema", [], |row| {
            row.get::<_, usize>(0)
        })?;
        let resolved_scope = scope.resolve()?;
        let scope = &*resolved_scope;
        let row_limit = sql_limit(limit)?;

        // Sanitize FTS query: escape double quotes, wrap tokens in quotes.
        let sanitized: String = query
            .split_whitespace()
            .map(|w| format!("\"{}\"", w.replace('"', "")))
            .collect::<Vec<_>>()
            .join(" ");

        if sanitized.is_empty() {
            return Ok(Vec::new());
        }

        let (vis, vis_params) = scope.visibility_sql("n.owner_agent", 5);
        let sql = format!(
            "SELECT n.id, n.node_type, n.title, n.content, n.tags,
                    n.created_at, n.updated_at, n.source_project, n.owner_agent,
                    rank
             FROM nodes_fts f
             JOIN nodes n ON n.rowid = f.rowid
             WHERE nodes_fts MATCH ?1 AND {vis}
               AND (?2 IS NULL OR n.node_type = ?2)
               AND (?3 IS NULL OR n.source_project = ?3)
             ORDER BY rank
             LIMIT ?4"
        );
        let mut stmt = conn.prepare(&sql)?;

        // Match tags on the decoded node, just like query_by_tags. A negative
        // SQLite limit lets us stream past non-matches until the page is full.
        let node_type = node_type.map(NodeType::as_str);
        let row_limit = if tags.is_empty() { row_limit } else { -1 };
        let mut sql_params: Vec<&dyn rusqlite::ToSql> =
            vec![&sanitized, &node_type, &project, &row_limit];
        sql_params.extend(vis_params.iter().map(|owner| owner as &dyn rusqlite::ToSql));
        let mut rows = stmt.query(&sql_params[..])?;
        let mut results = Vec::new();
        while results.len() < limit
            && let Some(row) = rows.next()?
        {
            let node = row_to_node(row)?;
            if !tags.iter().all(|tag| node.tags.contains(tag)) {
                continue;
            }
            let rank: f64 = row.get(9)?;
            results.push(SearchResult {
                node,
                score: -rank, // FTS5 rank is negative (lower = better), invert for intuitive scoring
            });
        }
        Ok(results)
    }

    /// Find nodes directly related to the given node (both outbound and inbound edges).
    pub fn find_related(
        &self,
        scope: &KnowledgeScope,
        node_id: &str,
    ) -> anyhow::Result<Vec<(KnowledgeNode, Relation)>> {
        let mut connection = self.conn.lock();
        let conn = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        // Establish the SQLite snapshot before resolving policy; a busy store
        // must not park an operation while it retains an old permission.
        conn.query_row("SELECT COUNT(*) FROM sqlite_schema", [], |row| {
            row.get::<_, usize>(0)
        })?;
        let resolved_scope = scope.resolve()?;
        let scope = &*resolved_scope;
        if !Self::node_is_visible(&conn, scope, node_id)? {
            return Ok(Vec::new());
        }
        let (vis_edge, vis_params) = scope.visibility_sql("e.owner_agent", 2);
        let (vis_node, _) = scope.visibility_sql("n.owner_agent", 2);
        let sql = format!(
            "SELECT DISTINCT n.id, n.node_type, n.title, n.content, n.tags,
                    n.created_at, n.updated_at, n.source_project, n.owner_agent,
                    e.relation
             FROM edges e
             JOIN nodes n ON n.id = e.to_id
             WHERE e.from_id = ?1 AND {vis_edge} AND {vis_node}
             UNION
             SELECT DISTINCT n.id, n.node_type, n.title, n.content, n.tags,
                    n.created_at, n.updated_at, n.source_project, n.owner_agent,
                    e.relation
             FROM edges e
             JOIN nodes n ON n.id = e.from_id
             WHERE e.to_id = ?1 AND {vis_edge} AND {vis_node}"
        );
        let mut stmt = conn.prepare(&sql)?;

        let mut sql_params: Vec<&dyn rusqlite::ToSql> = vec![&node_id];
        sql_params.extend(vis_params.iter().map(|owner| owner as &dyn rusqlite::ToSql));
        let mut results = Vec::new();
        let mut rows = stmt.query(&sql_params[..])?;
        while let Some(row) = rows.next()? {
            let node = row_to_node(row)?;
            let relation_str: String = row.get(9)?;
            let relation = Relation::parse(&relation_str)?;
            results.push((node, relation));
        }
        Ok(results)
    }

    /// Find nodes reached by edges leaving the given node.
    pub fn find_outbound(
        &self,
        scope: &KnowledgeScope,
        node_id: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<(KnowledgeNode, Relation)>> {
        self.neighbors_directed(scope, node_id, limit, Direction::Outbound)
    }

    /// Find nodes with edges pointing to the given node.
    pub fn find_inbound(
        &self,
        scope: &KnowledgeScope,
        node_id: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<(KnowledgeNode, Relation)>> {
        self.neighbors_directed(scope, node_id, limit, Direction::Inbound)
    }

    fn neighbors_directed(
        &self,
        scope: &KnowledgeScope,
        node_id: &str,
        limit: usize,
        direction: Direction,
    ) -> anyhow::Result<Vec<(KnowledgeNode, Relation)>> {
        let mut connection = self.conn.lock();
        let conn = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        // Establish the SQLite snapshot before resolving policy; a busy store
        // must not park an operation while it retains an old permission.
        conn.query_row("SELECT COUNT(*) FROM sqlite_schema", [], |row| {
            row.get::<_, usize>(0)
        })?;
        let resolved_scope = scope.resolve()?;
        let scope = &*resolved_scope;
        if !Self::node_is_visible(&conn, scope, node_id)? {
            return Ok(Vec::new());
        }
        let limit = sql_limit(limit)?;
        let (anchor, joined) = match direction {
            Direction::Outbound => ("e.from_id", "e.to_id"),
            Direction::Inbound => ("e.to_id", "e.from_id"),
        };
        let (vis_edge, vis_params) = scope.visibility_sql("e.owner_agent", 3);
        let (vis_node, _) = scope.visibility_sql("n.owner_agent", 3);
        // DISTINCT collapses per-owner copies of the same relation that
        // become jointly visible through a read allowlist.
        let sql = format!(
            "SELECT DISTINCT n.id, n.node_type, n.title, n.content, n.tags,
                    n.created_at, n.updated_at, n.source_project, n.owner_agent,
                    e.relation
             FROM edges e
             JOIN nodes n ON n.id = {joined}
             WHERE {anchor} = ?1 AND {vis_edge} AND {vis_node}
             ORDER BY n.created_at DESC, n.id ASC
             LIMIT ?2"
        );
        let mut stmt = conn.prepare(&sql)?;

        let mut sql_params: Vec<&dyn rusqlite::ToSql> = vec![&node_id, &limit];
        sql_params.extend(vis_params.iter().map(|owner| owner as &dyn rusqlite::ToSql));
        let mut results = Vec::new();
        let mut rows = stmt.query(&sql_params[..])?;
        while let Some(row) = rows.next()? {
            let node = row_to_node(row)?;
            let relation_str: String = row.get(9)?;
            let relation = Relation::parse(&relation_str)?;
            results.push((node, relation));
        }
        Ok(results)
    }

    /// Query nodes by type, ordered by most recently updated.
    pub fn query_by_type(
        &self,
        scope: &KnowledgeScope,
        node_type: NodeType,
        limit: usize,
    ) -> anyhow::Result<Vec<KnowledgeNode>> {
        let mut connection = self.conn.lock();
        let conn = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        // Establish the SQLite snapshot before resolving policy; a busy store
        // must not park an operation while it retains an old permission.
        conn.query_row("SELECT COUNT(*) FROM sqlite_schema", [], |row| {
            row.get::<_, usize>(0)
        })?;
        let resolved_scope = scope.resolve()?;
        let scope = &*resolved_scope;
        let limit = sql_limit(limit)?;
        let (vis, vis_params) = scope.visibility_sql("owner_agent", 3);
        let sql = format!(
            "SELECT id, node_type, title, content, tags, created_at, updated_at, source_project, owner_agent
             FROM nodes WHERE node_type = ?1 AND {vis} ORDER BY updated_at DESC LIMIT ?2"
        );
        let mut stmt = conn.prepare(&sql)?;

        let node_type_str = node_type.as_str();
        let mut sql_params: Vec<&dyn rusqlite::ToSql> = vec![&node_type_str, &limit];
        sql_params.extend(vis_params.iter().map(|owner| owner as &dyn rusqlite::ToSql));
        let mut results = Vec::new();
        let mut rows = stmt.query(&sql_params[..])?;
        while let Some(row) = rows.next()? {
            results.push(row_to_node(row)?);
        }
        Ok(results)
    }

    /// Find outbound nodes matching a relation and node type.
    pub fn find_outbound_by_relation_and_type(
        &self,
        scope: &KnowledgeScope,
        node_id: &str,
        relation: Relation,
        node_type: NodeType,
        limit: usize,
    ) -> anyhow::Result<Vec<KnowledgeNode>> {
        self.neighbors_by_relation_and_type(
            scope,
            node_id,
            relation,
            node_type,
            limit,
            Direction::Outbound,
        )
    }

    /// Find inbound nodes matching a relation and node type.
    pub fn find_inbound_by_relation_and_type(
        &self,
        scope: &KnowledgeScope,
        node_id: &str,
        relation: Relation,
        node_type: NodeType,
        limit: usize,
    ) -> anyhow::Result<Vec<KnowledgeNode>> {
        self.neighbors_by_relation_and_type(
            scope,
            node_id,
            relation,
            node_type,
            limit,
            Direction::Inbound,
        )
    }

    fn neighbors_by_relation_and_type(
        &self,
        scope: &KnowledgeScope,
        node_id: &str,
        relation: Relation,
        node_type: NodeType,
        limit: usize,
        direction: Direction,
    ) -> anyhow::Result<Vec<KnowledgeNode>> {
        let mut connection = self.conn.lock();
        let conn = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        // Establish the SQLite snapshot before resolving policy; a busy store
        // must not park an operation while it retains an old permission.
        conn.query_row("SELECT COUNT(*) FROM sqlite_schema", [], |row| {
            row.get::<_, usize>(0)
        })?;
        let resolved_scope = scope.resolve()?;
        let scope = &*resolved_scope;
        if !Self::node_is_visible(&conn, scope, node_id)? {
            return Ok(Vec::new());
        }
        let limit = sql_limit(limit)?;
        let (anchor, joined) = match direction {
            Direction::Outbound => ("e.from_id", "e.to_id"),
            Direction::Inbound => ("e.to_id", "e.from_id"),
        };
        let (vis_edge, vis_params) = scope.visibility_sql("e.owner_agent", 5);
        let (vis_node, _) = scope.visibility_sql("n.owner_agent", 5);
        let sql = format!(
            "SELECT DISTINCT n.id, n.node_type, n.title, n.content, n.tags,
                    n.created_at, n.updated_at, n.source_project, n.owner_agent
             FROM edges e
             JOIN nodes n ON n.id = {joined}
             WHERE {anchor} = ?1 AND e.relation = ?2 AND n.node_type = ?3
               AND {vis_edge} AND {vis_node}
             ORDER BY n.created_at DESC, n.id ASC
             LIMIT ?4"
        );
        let mut stmt = conn.prepare(&sql)?;

        let relation_str = relation.as_str();
        let node_type_str = node_type.as_str();
        let mut sql_params: Vec<&dyn rusqlite::ToSql> =
            vec![&node_id, &relation_str, &node_type_str, &limit];
        sql_params.extend(vis_params.iter().map(|owner| owner as &dyn rusqlite::ToSql));
        let mut results = Vec::new();
        let mut rows = stmt.query(&sql_params[..])?;
        while let Some(row) = rows.next()? {
            results.push(row_to_node(row)?);
        }
        Ok(results)
    }

    /// Maximum allowed subgraph traversal depth.
    const MAX_SUBGRAPH_DEPTH: usize = 100;

    /// Extract a subgraph starting from `root_id` up to `depth` hops.
    /// `depth` must be between 1 and `MAX_SUBGRAPH_DEPTH` (100).
    /// Uses a recursive CTE for efficient single-query bidirectional
    /// traversal. Traversal never crosses edges or nodes outside the
    /// scope, so invisible regions of the graph are neither returned
    /// nor used as bridges.
    pub fn get_subgraph(
        &self,
        scope: &KnowledgeScope,
        root_id: &str,
        depth: usize,
    ) -> anyhow::Result<(Vec<KnowledgeNode>, Vec<KnowledgeEdge>)> {
        if depth == 0 {
            anyhow::bail!("subgraph depth must be greater than 0");
        }
        let depth = depth.min(Self::MAX_SUBGRAPH_DEPTH);
        let mut connection = self.conn.lock();
        let conn = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        // Establish the SQLite snapshot before resolving policy; a busy store
        // must not park an operation while it retains an old permission.
        conn.query_row("SELECT COUNT(*) FROM sqlite_schema", [], |row| {
            row.get::<_, usize>(0)
        })?;
        let resolved_scope = scope.resolve()?;
        let scope = &*resolved_scope;

        let (vis_root, vis_params) = scope.visibility_sql("root.owner_agent", 3);
        let (vis_edge, _) = scope.visibility_sql("e.owner_agent", 3);
        let (vis_step, _) = scope.visibility_sql("sn.owner_agent", 3);
        let (vis_node, _) = scope.visibility_sql("n.owner_agent", 3);

        // Collect reachable node IDs via recursive CTE (bidirectional traversal).
        let node_sql = format!(
            "WITH RECURSIVE reachable(id, depth) AS (
                SELECT root.id, 0 FROM nodes root
                WHERE root.id = ?1 AND {vis_root}
                UNION
                SELECT sn.id, r.depth + 1
                FROM reachable r
                JOIN edges e ON e.from_id = r.id OR e.to_id = r.id
                JOIN nodes sn ON sn.id = CASE WHEN e.from_id = r.id THEN e.to_id ELSE e.from_id END
                WHERE r.depth < ?2 AND {vis_edge} AND {vis_step}
             )
             SELECT DISTINCT n.id, n.node_type, n.title, n.content, n.tags,
                    n.created_at, n.updated_at, n.source_project, n.owner_agent
             FROM reachable rc
             JOIN nodes n ON n.id = rc.id
             WHERE {vis_node}"
        );
        let mut node_stmt = conn.prepare(&node_sql)?;

        let depth_param = depth as i64;
        let mut sql_params: Vec<&dyn rusqlite::ToSql> = vec![&root_id, &depth_param];
        sql_params.extend(vis_params.iter().map(|owner| owner as &dyn rusqlite::ToSql));

        let mut nodes = Vec::new();
        let mut node_ids: HashSet<String> = HashSet::new();
        let mut rows = node_stmt.query(&sql_params[..])?;
        while let Some(row) = rows.next()? {
            let node = row_to_node(row)?;
            node_ids.insert(node.id.clone());
            nodes.push(node);
        }
        drop(rows);

        // Collect all visible edges where both endpoints are in the
        // subgraph, collapsing per-owner copies of the same edge.
        let (vis_edge_only, edge_vis_params) = scope.visibility_sql("owner_agent", 1);
        let edge_sql =
            format!("SELECT DISTINCT from_id, to_id, relation FROM edges WHERE {vis_edge_only}");
        let mut edge_stmt = conn.prepare(&edge_sql)?;

        let edge_params: Vec<&dyn rusqlite::ToSql> = edge_vis_params
            .iter()
            .map(|owner| owner as &dyn rusqlite::ToSql)
            .collect();
        let mut edges = Vec::new();
        let mut edge_rows = edge_stmt.query(&edge_params[..])?;
        while let Some(row) = edge_rows.next()? {
            let from_id: String = row.get(0)?;
            let to_id: String = row.get(1)?;
            if node_ids.contains(&from_id) && node_ids.contains(&to_id) {
                let relation_str: String = row.get(2)?;
                let relation = Relation::parse(&relation_str)?;
                edges.push(KnowledgeEdge {
                    from_id,
                    to_id,
                    relation,
                });
            }
        }

        Ok((nodes, edges))
    }

    /// Find experts associated with the given tags via `authored_by` edges.
    pub fn find_experts(
        &self,
        scope: &KnowledgeScope,
        tags: &[String],
    ) -> anyhow::Result<Vec<SearchResult>> {
        let mut connection = self.conn.lock();
        let conn = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        conn.query_row("SELECT COUNT(*) FROM sqlite_schema", [], |row| {
            row.get::<_, usize>(0)
        })?;
        let resolved_scope = scope.resolve()?;
        let scope = &*resolved_scope;
        let (vis_node, owners) = scope.visibility_sql("n.owner_agent", 1);
        let (vis_edge, _) = scope.visibility_sql("e.owner_agent", 1);
        let (vis_expert, _) = scope.visibility_sql("x.owner_agent", 1);
        let sql = format!(
            "SELECT DISTINCT n.id, n.tags, x.id, x.node_type, x.title, x.content, x.tags,
                    x.created_at, x.updated_at, x.source_project, x.owner_agent
             FROM nodes n JOIN edges e ON e.from_id = n.id
             JOIN nodes x ON x.id = e.to_id
             WHERE e.relation = 'authored_by' AND x.node_type = 'expert'
               AND {vis_node} AND {vis_edge} AND {vis_expert}"
        );
        let params: Vec<&dyn rusqlite::ToSql> = owners
            .iter()
            .map(|owner| owner as &dyn rusqlite::ToSql)
            .collect();
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params.as_slice())?;
        let mut experts: HashMap<String, SearchResult> = HashMap::new();
        while let Some(row) = rows.next()? {
            let stored_tags: String = row.get(1)?;
            let matching_tags: Vec<&str> = stored_tags
                .split(',')
                .map(str::trim)
                .filter(|tag| !tag.is_empty())
                .collect();
            if !tags.iter().all(|tag| matching_tags.contains(&tag.as_str())) {
                continue;
            }
            let id: String = row.get(2)?;
            if let Some(result) = experts.get_mut(&id) {
                result.score += 1.0;
                continue;
            }
            let node = row_to_node_at(row, 2)?;
            experts.insert(id, SearchResult { node, score: 1.0 });
        }
        let mut results: Vec<SearchResult> = experts.into_values().collect();

        results.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(results)
    }

    /// Return summary statistics for the scope-visible part of the graph.
    pub fn stats(&self, scope: &KnowledgeScope) -> anyhow::Result<GraphStats> {
        let mut connection = self.conn.lock();
        let conn = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        // Establish the SQLite snapshot before resolving policy; a busy store
        // must not park an operation while it retains an old permission.
        conn.query_row("SELECT COUNT(*) FROM sqlite_schema", [], |row| {
            row.get::<_, usize>(0)
        })?;
        let resolved_scope = scope.resolve()?;
        let scope = &*resolved_scope;
        let (vis, vis_params) = scope.visibility_sql("owner_agent", 1);
        let plain_params: Vec<&dyn rusqlite::ToSql> = vis_params
            .iter()
            .map(|owner| owner as &dyn rusqlite::ToSql)
            .collect();

        let total_nodes: usize = conn.query_row(
            &format!("SELECT COUNT(*) FROM nodes WHERE {vis}"),
            &plain_params[..],
            |r| r.get(0),
        )?;

        let (vis_e, _) = scope.visibility_sql("e.owner_agent", 1);
        let (vis_a, _) = scope.visibility_sql("a.owner_agent", 1);
        let (vis_b, _) = scope.visibility_sql("b.owner_agent", 1);
        let total_edges: usize = conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM (
                    SELECT DISTINCT e.from_id, e.to_id, e.relation
                    FROM edges e
                    JOIN nodes a ON a.id = e.from_id
                    JOIN nodes b ON b.id = e.to_id
                    WHERE {vis_e} AND {vis_a} AND {vis_b}
                 )"
            ),
            &plain_params[..],
            |r| r.get(0),
        )?;

        let mut by_type = HashMap::new();
        {
            let mut stmt = conn.prepare(&format!(
                "SELECT node_type, COUNT(*) FROM nodes WHERE {vis} GROUP BY node_type"
            ))?;
            let mut rows = stmt.query(&plain_params[..])?;
            while let Some(row) = rows.next()? {
                let t: String = row.get(0)?;
                let c: usize = row.get(1)?;
                by_type.insert(t, c);
            }
        }

        // Top 10 tags by frequency.
        let mut tag_counts: HashMap<String, usize> = HashMap::new();
        {
            let mut stmt = conn.prepare(&format!(
                "SELECT tags FROM nodes WHERE tags != '' AND {vis}"
            ))?;
            let mut rows = stmt.query(&plain_params[..])?;
            while let Some(row) = rows.next()? {
                let tags_str: String = row.get(0)?;
                for tag in tags_str.split(',') {
                    let tag = tag.trim();
                    if !tag.is_empty() {
                        *tag_counts.entry(tag.to_string()).or_default() += 1;
                    }
                }
            }
        }
        let mut top_tags: Vec<(String, usize)> = tag_counts.into_iter().collect();
        top_tags.sort_by_key(|tag| std::cmp::Reverse(tag.1));
        top_tags.truncate(10);

        Ok(GraphStats {
            total_nodes,
            total_edges,
            nodes_by_type: by_type,
            top_tags,
        })
    }
}

/// Direction of an edge relative to the anchor node in neighbor lookups.
#[derive(Clone, Copy)]
enum Direction {
    Outbound,
    Inbound,
}

/// Parse a database row into a `KnowledgeNode`.
fn row_to_node(row: &rusqlite::Row<'_>) -> anyhow::Result<KnowledgeNode> {
    row_to_node_at(row, 0)
}

fn row_to_node_at(row: &rusqlite::Row<'_>, offset: usize) -> anyhow::Result<KnowledgeNode> {
    let id: String = row.get(offset)?;
    let node_type_str: String = row.get(offset + 1)?;
    let title: String = row.get(offset + 2)?;
    let content: String = row.get(offset + 3)?;
    let tags_str: String = row.get(offset + 4)?;
    let created_at_str: String = row.get(offset + 5)?;
    let updated_at_str: String = row.get(offset + 6)?;
    let source_project: Option<String> = row.get(offset + 7)?;
    let owner_agent: Option<String> = row.get(offset + 8)?;

    let tags: Vec<String> = tags_str
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let created_at = DateTime::parse_from_rfc3339(&created_at_str)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now());
    let updated_at = DateTime::parse_from_rfc3339(&updated_at_str)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now());

    Ok(KnowledgeNode {
        id,
        node_type: NodeType::parse(&node_type_str)?,
        title,
        content,
        tags,
        created_at,
        updated_at,
        source_project,
        owner_agent,
    })
}

fn sql_limit(limit: usize) -> anyhow::Result<i64> {
    i64::try_from(limit).context("knowledge graph query limit exceeds SQLite range")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::TempDir;
    use zeroclaw_config::live::LiveConfig;
    use zeroclaw_config::schema::Config;

    const TEST_AGENT: &str = "test-agent";

    /// Publish one config edit through the storage a live scope reads.
    fn publish(live: &LiveConfig, edit: impl FnOnce(&mut Config)) {
        let mut next = live.snapshot();
        edit(&mut next);
        let revision = live.next_revision().unwrap();
        live.publish(revision, next).unwrap();
    }

    #[test]
    fn retained_live_scope_rechecks_after_connection_wait() {
        let tmp = TempDir::new().unwrap();
        let graph = Arc::new(KnowledgeGraph::new(&tmp.path().join("graph.db"), 100).unwrap());
        let mut config = Config::default();
        config.knowledge.enabled = true;
        config.agents.insert("a".into(), Default::default());
        config.agents.insert("b".into(), Default::default());
        config
            .agents
            .get_mut("a")
            .unwrap()
            .workspace
            .read_knowledge_from = vec!["b".into()];
        let live = LiveConfig::new(config);
        let scope = KnowledgeScope::live_agent("a", live.handle());
        let b = agent("b");
        let id = graph
            .add_node(&b, NodeType::Pattern, "private", "secret", &[], None)
            .unwrap();
        assert!(graph.get_node(&scope, &id).unwrap().is_some());
        let storage = graph.conn.lock();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let worker_graph = Arc::clone(&graph);
        let worker_scope = scope.clone();
        let worker_id = id.clone();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            worker_graph.get_node(&worker_scope, &worker_id).unwrap()
        });
        started_rx.recv().unwrap();
        publish(&live, |config| {
            config
                .agents
                .get_mut("a")
                .unwrap()
                .workspace
                .read_knowledge_from
                .clear();
        });
        drop(storage);
        assert!(worker.join().unwrap().is_none());
        let later = graph
            .add_node(&b, NodeType::Pattern, "later", "secret", &[], None)
            .unwrap();
        assert!(graph.get_node(&scope, &later).unwrap().is_none());
        assert_eq!(graph.stats(&scope).unwrap().total_nodes, 0);
        publish(&live, |config| {
            config
                .agents
                .get_mut("a")
                .unwrap()
                .workspace
                .read_knowledge_from = vec!["b".into()];
            config.agents.get_mut("b").unwrap().enabled = false;
        });
        assert_eq!(
            graph.stats(&scope).unwrap().total_nodes,
            2,
            "configured disabled sibling remains an explicit read source"
        );
        publish(&live, |config| {
            config.agents.get_mut("a").unwrap().enabled = false
        });
        assert!(graph.stats(&scope).is_err());
        assert!(
            graph
                .add_node(&scope, NodeType::Pattern, "denied", "", &[], None)
                .is_err()
        );
    }

    #[test]
    fn retained_live_write_rechecks_after_sqlite_writer_wait() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("graph.db");
        let graph = Arc::new(KnowledgeGraph::new(&path, 100).unwrap());
        let mut config = Config::default();
        config.knowledge.enabled = true;
        config.knowledge.db_path = path.to_string_lossy().into_owned();
        config.agents.insert("a".into(), Default::default());
        let live = LiveConfig::new(config);
        let scope = KnowledgeScope::live_agent("a", live.handle());
        let mut independent = Connection::open(path).unwrap();
        let tx = independent
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let worker_graph = Arc::clone(&graph);
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            worker_graph.add_node(
                &scope,
                NodeType::Pattern,
                "queued",
                "must not write",
                &[],
                None,
            )
        });
        started_rx.recv().unwrap();
        {
            // A config commit stages its edit on a snapshot while it holds
            // config serialization, then publishes. Config-side probes use a
            // separate, read-only, nonwaiting connection: they must not
            // request the blocked writer or the tool's graph mutex.
            let mut config_write = live.snapshot();
            config_write.agents.get_mut("a").unwrap().enabled = false;
            let before: i64 = tx
                .query_row("PRAGMA schema_version", [], |row| row.get(0))
                .unwrap();
            KnowledgeGraph::export_existing_owner(&config_write.knowledge.resolved_db_path(), "a")
                .unwrap();
            assert!(
                zeroclaw_config::alias_refs::create_map_key_checked(
                    &mut config_write,
                    "agents",
                    "fresh"
                )
                .unwrap()
            );
            // Property-path creation runs the same nonwaiting probe.
            assert!(
                config_write
                    .ensure_map_key_for_path("agents.autofresh.enabled")
                    .is_ok()
            );
            assert!(config_write.agents.contains_key("autofresh"));
            let after: i64 = tx
                .query_row("PRAGMA schema_version", [], |row| row.get(0))
                .unwrap();
            assert_eq!(
                before, after,
                "config-side probes must not initialize schema"
            );
            let revision = live.next_revision().unwrap();
            live.publish(revision, config_write).unwrap();
        }
        tx.commit().unwrap();
        assert!(worker.join().unwrap().is_err());
        assert_eq!(graph.count_owner("a").unwrap(), 0);
    }

    #[test]
    fn archived_owner_fences_new_nodes_updates_and_foreign_edges() {
        for change in ["new-node", "update", "foreign-edge", "recreate"] {
            let tmp = TempDir::new().unwrap();
            let path = tmp.path().join("graph.db");
            let graph = KnowledgeGraph::new(&path, 100).unwrap();
            let other = KnowledgeGraph::new(&path, 100).unwrap();
            let owner = agent("a");
            let node = graph
                .add_node(&owner, NodeType::Pattern, "old", "old bytes", &[], None)
                .unwrap();
            let snapshot = graph.export_owner("a").unwrap();
            // This is the exact exported set that has crossed the archive gate.
            let archive = tmp.path().join("archive.json");
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&archive)
                .unwrap();
            use std::io::Write;
            file.write_all(&serde_json::to_vec(&snapshot).unwrap())
                .unwrap();
            file.sync_all().unwrap();
            match change {
                "update" => {
                    other
                        .conn
                        .lock()
                        .execute(
                            "UPDATE nodes SET content = 'new bytes' WHERE id = ?1",
                            [&node],
                        )
                        .unwrap();
                }
                "foreign-edge" => {
                    let peer = other
                        .add_node(&agent("b"), NodeType::Expert, "peer", "", &[], None)
                        .unwrap();
                    other
                        .add_edge(
                            &KnowledgeScope::unrestricted(),
                            &peer,
                            &node,
                            Relation::Uses,
                        )
                        .unwrap();
                }
                "recreate" => {
                    other.purge_owner("a").unwrap();
                    other
                        .add_node(
                            &owner,
                            NodeType::Pattern,
                            "new incarnation",
                            "new bytes",
                            &[],
                            None,
                        )
                        .unwrap();
                }
                _ => {
                    other
                        .add_node(&owner, NodeType::Pattern, "new", "new bytes", &[], None)
                        .unwrap();
                }
            }
            let before = other.export_owner("a").unwrap();
            assert!(
                graph.purge_archived_owner("a", &snapshot).is_err(),
                "{change}"
            );
            assert_eq!(
                other.export_owner("a").unwrap(),
                before,
                "{change}: changed generation was removed"
            );
            let retry = other.export_owner("a").unwrap();
            graph.purge_archived_owner("a", &retry).unwrap();
            assert_eq!(other.count_owner("a").unwrap(), 0);
        }
    }

    #[test]
    fn archived_edge_only_owner_fences_identical_tuple_after_recreation() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("graph.db");
        let graph = KnowledgeGraph::new(&path, 100).unwrap();
        let a = graph
            .add_node(&agent("b"), NodeType::Pattern, "a", "", &[], None)
            .unwrap();
        let b = graph
            .add_node(&agent("b"), NodeType::Pattern, "b", "", &[], None)
            .unwrap();
        graph
            .add_edge(
                &KnowledgeScope::for_agent("retired", vec!["b".into()]),
                &a,
                &b,
                Relation::Uses,
            )
            .unwrap();
        let old = graph.export_owner("retired").unwrap();
        graph.purge_archived_owner("retired", &old).unwrap();
        let mut config = Config::default();
        config.knowledge.db_path = path.to_string_lossy().into_owned();
        zeroclaw_config::alias_refs::create_map_key_checked(&mut config, "agents", "retired")
            .unwrap();
        let reopened = KnowledgeGraph::new(&path, 100).unwrap();
        reopened
            .add_edge(
                &KnowledgeScope::for_agent("retired", vec!["b".into()]),
                &a,
                &b,
                Relation::Uses,
            )
            .unwrap();
        let new = reopened.export_owner("retired").unwrap();
        assert_eq!(old["edges"], new["edges"]);
        assert_ne!(old["edge_generations"], new["edge_generations"]);
        assert!(graph.purge_archived_owner("retired", &old).is_err());
        assert_eq!(reopened.export_owner("retired").unwrap(), new);
        reopened.purge_archived_owner("retired", &new).unwrap();
        assert_eq!(reopened.count_owner("retired").unwrap(), 0);
    }

    #[test]
    fn edge_generation_migration_preserves_rows_and_legacy_insertions() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("graph.db");
        let graph = KnowledgeGraph::new(&path, 100).unwrap();
        let a = graph
            .add_node(&agent("a"), NodeType::Pattern, "a", "", &[], None)
            .unwrap();
        let b = graph
            .add_node(&agent("a"), NodeType::Pattern, "b", "", &[], None)
            .unwrap();
        graph.add_edge(&agent("a"), &a, &b, Relation::Uses).unwrap();
        let before = graph.export_owner("a").unwrap();
        graph.conn.lock().execute_batch("DROP TRIGGER edges_insertion_generation; ALTER TABLE edges DROP COLUMN generation;").unwrap();
        assert!(KnowledgeGraph::export_existing_owner(&path, "a").is_err());
        let migrated = KnowledgeGraph::new(&path, 100).unwrap();
        let after = migrated.export_owner("a").unwrap();
        assert_eq!(before["nodes"], after["nodes"]);
        assert_eq!(before["edges"], after["edges"]);
        assert_eq!(
            after["edge_generations"][0]["generation"]
                .as_str()
                .unwrap()
                .len(),
            32
        );
        let reopened = KnowledgeGraph::new(&path, 100).unwrap();
        assert_eq!(reopened.export_owner("a").unwrap(), after);
        reopened.conn.lock().execute("INSERT INTO edges (from_id,to_id,relation,owner_agent) VALUES (?1,?2,'uses','legacy')", params![a,b]).unwrap();
        assert_eq!(
            reopened.export_owner("legacy").unwrap()["edge_generations"][0]["generation"]
                .as_str()
                .unwrap()
                .len(),
            32
        );
    }

    fn agent(alias: &str) -> KnowledgeScope {
        KnowledgeScope::for_agent(alias, Vec::new())
    }

    fn agent_reading_from(alias: &str, read_from: &[&str]) -> KnowledgeScope {
        KnowledgeScope::for_agent(alias, read_from.iter().map(|s| s.to_string()))
    }

    fn test_graph() -> (TempDir, KnowledgeGraph, KnowledgeScope) {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("knowledge.db");
        let graph = KnowledgeGraph::new(&db_path, 1000).unwrap();
        (tmp, graph, agent(TEST_AGENT))
    }

    #[test]
    fn add_node_returns_unique_id() {
        let (_tmp, graph, scope) = test_graph();
        let id1 = graph
            .add_node(
                &scope,
                NodeType::Pattern,
                "Caching",
                "Use Redis for caching",
                &["redis".into()],
                None,
            )
            .unwrap();
        let id2 = graph
            .add_node(&scope, NodeType::Lesson, "Lesson A", "Content A", &[], None)
            .unwrap();
        assert_ne!(id1, id2);
    }

    #[test]
    fn get_node_returns_stored_data() {
        let (_tmp, graph, scope) = test_graph();
        let id = graph
            .add_node(
                &scope,
                NodeType::Decision,
                "Use Postgres",
                "Chose Postgres over MySQL",
                &["database".into(), "postgres".into()],
                Some("project_alpha"),
            )
            .unwrap();

        let node = graph.get_node(&scope, &id).unwrap().unwrap();
        assert_eq!(node.title, "Use Postgres");
        assert_eq!(node.node_type, NodeType::Decision);
        assert_eq!(node.tags, vec!["database", "postgres"]);
        assert_eq!(node.source_project.as_deref(), Some("project_alpha"));
        assert_eq!(node.owner_agent.as_deref(), Some(TEST_AGENT));
    }

    #[test]
    fn get_node_missing_returns_none() {
        let (_tmp, graph, scope) = test_graph();
        assert!(graph.get_node(&scope, "nonexistent").unwrap().is_none());
    }

    #[test]
    fn add_edge_creates_relationship() {
        let (_tmp, graph, scope) = test_graph();
        let id1 = graph
            .add_node(&scope, NodeType::Pattern, "P1", "Pattern one", &[], None)
            .unwrap();
        let id2 = graph
            .add_node(&scope, NodeType::Technology, "T1", "Tech one", &[], None)
            .unwrap();

        graph.add_edge(&scope, &id1, &id2, Relation::Uses).unwrap();

        // Outbound: from id1 → id2
        let outbound = graph.find_outbound(&scope, &id1, 10).unwrap();
        assert!(
            outbound
                .iter()
                .any(|(n, r)| n.id == id2 && *r == Relation::Uses)
        );

        // Inbound: id2 sees id1 via the same edge
        let inbound = graph.find_inbound(&scope, &id2, 10).unwrap();
        assert!(
            inbound
                .iter()
                .any(|(n, r)| n.id == id1 && *r == Relation::Uses)
        );

        // Bidirectional related lookup still sees both directions.
        let related = graph.find_related(&scope, &id2).unwrap();
        assert!(
            related
                .iter()
                .any(|(n, r)| n.id == id1 && *r == Relation::Uses)
        );
    }

    #[test]
    fn add_edge_rejects_missing_node() {
        let (_tmp, graph, scope) = test_graph();
        let id = graph
            .add_node(&scope, NodeType::Lesson, "L1", "Lesson", &[], None)
            .unwrap();
        let err = graph
            .add_edge(&scope, &id, "nonexistent", Relation::Extends)
            .unwrap_err();
        assert!(err.to_string().contains("target node not found"));
    }

    #[test]
    fn query_by_tags_filters_correctly() {
        let (_tmp, graph, scope) = test_graph();
        graph
            .add_node(
                &scope,
                NodeType::Pattern,
                "P1",
                "Content",
                &["rust".into(), "async".into()],
                None,
            )
            .unwrap();
        graph
            .add_node(
                &scope,
                NodeType::Pattern,
                "P2",
                "Content",
                &["rust".into()],
                None,
            )
            .unwrap();
        graph
            .add_node(
                &scope,
                NodeType::Pattern,
                "P3",
                "Content",
                &["python".into()],
                None,
            )
            .unwrap();

        let results = graph.query_by_tags(&scope, &["rust".into()]).unwrap();
        assert_eq!(results.len(), 2);

        let results = graph
            .query_by_tags(&scope, &["rust".into(), "async".into()])
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "P1");
    }

    #[test]
    fn query_by_similarity_returns_ranked_results() {
        let (_tmp, graph, scope) = test_graph();
        graph
            .add_node(
                &scope,
                NodeType::Decision,
                "Choose Rust for performance",
                "Rust gives memory safety and speed",
                &["rust".into()],
                None,
            )
            .unwrap();
        graph
            .add_node(
                &scope,
                NodeType::Lesson,
                "Python scaling issues",
                "Python had GIL bottleneck",
                &["python".into()],
                None,
            )
            .unwrap();

        let results = graph
            .query_by_similarity(&scope, "Rust performance", 10)
            .unwrap();
        assert!(!results.is_empty());
        assert!(results[0].score > 0.0);
    }

    #[test]
    fn subgraph_traversal_collects_connected_nodes() {
        let (_tmp, graph, scope) = test_graph();
        let a = graph
            .add_node(&scope, NodeType::Pattern, "A", "Node A", &[], None)
            .unwrap();
        let b = graph
            .add_node(&scope, NodeType::Pattern, "B", "Node B", &[], None)
            .unwrap();
        let c = graph
            .add_node(&scope, NodeType::Pattern, "C", "Node C", &[], None)
            .unwrap();
        graph.add_edge(&scope, &a, &b, Relation::Extends).unwrap();
        graph.add_edge(&scope, &b, &c, Relation::Uses).unwrap();

        // Forward traversal from A reaches all 3 nodes.
        let (nodes, edges) = graph.get_subgraph(&scope, &a, 2).unwrap();
        assert_eq!(nodes.len(), 3);
        assert_eq!(edges.len(), 2);

        // Bidirectional: starting from C with depth 2 also reaches A.
        let (nodes, edges) = graph.get_subgraph(&scope, &c, 2).unwrap();
        assert_eq!(nodes.len(), 3);
        assert_eq!(edges.len(), 2);
    }

    #[test]
    fn expert_ranking_by_authored_contributions() {
        let (_tmp, graph, scope) = test_graph();
        let expert = graph
            .add_node(
                &scope,
                NodeType::Expert,
                "zeroclaw_user",
                "Backend expert",
                &[],
                None,
            )
            .unwrap();
        let p1 = graph
            .add_node(
                &scope,
                NodeType::Pattern,
                "Cache pattern",
                "Redis caching",
                &["caching".into()],
                None,
            )
            .unwrap();
        let p2 = graph
            .add_node(
                &scope,
                NodeType::Pattern,
                "Queue pattern",
                "Message queue",
                &["caching".into()],
                None,
            )
            .unwrap();

        graph
            .add_edge(&scope, &p1, &expert, Relation::AuthoredBy)
            .unwrap();
        graph
            .add_edge(&scope, &p2, &expert, Relation::AuthoredBy)
            .unwrap();

        let experts = graph.find_experts(&scope, &["caching".into()]).unwrap();
        assert_eq!(experts.len(), 1);
        assert_eq!(experts[0].node.title, "zeroclaw_user");
        assert!((experts[0].score - 2.0).abs() < f64::EPSILON);
    }

    #[test]
    fn live_node_limit_is_scoped_to_the_open_graph() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("original.db");
        let next_path = tmp.path().join("replacement.db");
        let mut cfg = zeroclaw_config::schema::Config::default();
        cfg.knowledge.enabled = true;
        cfg.knowledge.db_path = path.display().to_string();
        cfg.knowledge.max_nodes = 1;
        let live = zeroclaw_config::live::LiveConfig::new(cfg.clone());
        let stale = tmp.path().join("stale").join("other.db");
        assert!(KnowledgeGraph::new_with_live_config(&stale, 1, Some(live.handle())).is_err());
        assert!(!stale.parent().unwrap().exists());
        let graph = KnowledgeGraph::new_with_live_config(&path, 1, Some(live.handle())).unwrap();
        let scope = agent(TEST_AGENT);
        let capture = || graph.add_node(&scope, NodeType::Lesson, "example", "note", &[], None);

        capture().unwrap();
        cfg.knowledge.max_nodes = 2;
        let stale = live.published_revision();
        assert!(live.publish(stale, cfg.clone()).is_err());
        assert!(capture().unwrap_err().to_string().contains("(1/1)"));

        cfg.knowledge.db_path = next_path.display().to_string();
        live.publish(live.next_revision().unwrap(), cfg.clone())
            .unwrap();
        assert!(
            capture()
                .unwrap_err()
                .to_string()
                .contains("database path changed")
        );
        assert!(!next_path.exists());
        assert_eq!(graph.stats(&scope).unwrap().total_nodes, 1);

        cfg.knowledge.db_path = path.display().to_string();
        live.publish(live.next_revision().unwrap(), cfg.clone())
            .unwrap();
        capture().unwrap();
        cfg.knowledge.max_nodes = 1;
        live.publish(live.next_revision().unwrap(), cfg).unwrap();
        assert!(capture().unwrap_err().to_string().contains("(2/1)"));
        assert_eq!(graph.stats(&scope).unwrap().total_nodes, 2);
    }

    #[test]
    fn max_nodes_limit_enforced() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("knowledge.db");
        let graph = KnowledgeGraph::new(&db_path, 2).unwrap();
        let scope = agent(TEST_AGENT);

        graph
            .add_node(&scope, NodeType::Lesson, "L1", "C1", &[], None)
            .unwrap();
        graph
            .add_node(&scope, NodeType::Lesson, "L2", "C2", &[], None)
            .unwrap();
        let err = graph
            .add_node(&scope, NodeType::Lesson, "L3", "C3", &[], None)
            .unwrap_err();
        assert!(err.to_string().contains("node limit reached"));
    }

    #[test]
    fn max_nodes_limit_is_atomic_across_connections() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("knowledge.db");
        // Create the schema before the workers contend on the admission path.
        drop(KnowledgeGraph::new(&db_path, 1).unwrap());

        let worker_count = 8;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(worker_count));
        let handles: Vec<_> = (0..worker_count)
            .map(|worker| {
                let barrier = std::sync::Arc::clone(&barrier);
                let db_path = db_path.clone();
                std::thread::spawn(move || {
                    let graph = KnowledgeGraph::new(&db_path, 1).unwrap();
                    barrier.wait();
                    graph
                        .add_node(
                            &agent(&format!("agent_{worker}")),
                            NodeType::Lesson,
                            &format!("worker {worker}"),
                            "concurrent admission",
                            &[],
                            None,
                        )
                        .is_ok()
                })
            })
            .collect();

        let admitted = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|admitted| *admitted)
            .count();
        assert_eq!(admitted, 1, "only the one global slot may be admitted");
        let graph = KnowledgeGraph::new(&db_path, 1).unwrap();
        assert_eq!(
            graph
                .stats(&KnowledgeScope::unrestricted())
                .unwrap()
                .total_nodes,
            1
        );
    }

    #[test]
    fn stats_reports_correct_counts() {
        let (_tmp, graph, scope) = test_graph();
        graph
            .add_node(&scope, NodeType::Pattern, "P", "C", &["rust".into()], None)
            .unwrap();
        graph
            .add_node(
                &scope,
                NodeType::Lesson,
                "L",
                "C",
                &["rust".into(), "async".into()],
                None,
            )
            .unwrap();

        let stats = graph.stats(&scope).unwrap();
        assert_eq!(stats.total_nodes, 2);
        assert_eq!(stats.nodes_by_type.get("pattern"), Some(&1));
        assert_eq!(stats.nodes_by_type.get("lesson"), Some(&1));
        assert!(!stats.top_tags.is_empty());
    }

    #[test]
    fn node_type_roundtrip() {
        for nt in NodeType::ALL {
            assert_eq!(NodeType::parse(nt.as_str()).unwrap(), *nt);
        }
        assert_eq!(
            NodeType::schema_values(),
            &[
                "pattern",
                "decision",
                "lesson",
                "expert",
                "technology",
                "client",
                "contact",
                "interaction",
            ],
        );
    }

    #[test]
    fn relation_roundtrip() {
        for r in Relation::ALL {
            assert_eq!(Relation::parse(r.as_str()).unwrap(), *r);
        }
        assert_eq!(
            Relation::schema_values(),
            &[
                "uses",
                "replaces",
                "extends",
                "authored_by",
                "applies_to",
                "manages_client",
                "contact_of",
                "interacted_with",
            ],
        );
    }

    #[test]
    fn client_relationship_types_roundtrip_through_queries() {
        let (_tmp, graph, scope) = test_graph();
        let client = graph
            .add_node(
                &scope,
                NodeType::Client,
                "Example Account",
                "Enterprise account for relationship tracking",
                &["enterprise".into()],
                None,
            )
            .unwrap();
        let contact = graph
            .add_node(
                &scope,
                NodeType::Contact,
                "Contact Alpha",
                "Primary technical contact",
                &["technical".into()],
                None,
            )
            .unwrap();
        let expert = graph
            .add_node(
                &scope,
                NodeType::Expert,
                "Expert Alpha",
                "Owns the account relationship",
                &["relationship-owner".into()],
                None,
            )
            .unwrap();
        let interaction = graph
            .add_node(
                &scope,
                NodeType::Interaction,
                "Discovery call",
                "Discussed integration requirements",
                &["call".into()],
                None,
            )
            .unwrap();

        graph
            .add_edge(&scope, &contact, &client, Relation::ContactOf)
            .unwrap();
        graph
            .add_edge(&scope, &expert, &client, Relation::ManagesClient)
            .unwrap();
        graph
            .add_edge(&scope, &client, &interaction, Relation::InteractedWith)
            .unwrap();

        let clients = graph.query_by_type(&scope, NodeType::Client, 10).unwrap();
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].id, client);

        let interactions = graph
            .find_outbound_by_relation_and_type(
                &scope,
                &client,
                Relation::InteractedWith,
                NodeType::Interaction,
                10,
            )
            .unwrap();
        assert_eq!(interactions.len(), 1);
        assert_eq!(interactions[0].id, interaction);

        let inbound = graph.find_inbound(&scope, &client, 10).unwrap();
        assert!(
            inbound
                .iter()
                .any(|(node, relation)| node.id == contact && *relation == Relation::ContactOf)
        );
        assert!(
            inbound
                .iter()
                .any(|(node, relation)| node.id == expert && *relation == Relation::ManagesClient)
        );
        let contacts = graph
            .find_inbound_by_relation_and_type(
                &scope,
                &client,
                Relation::ContactOf,
                NodeType::Contact,
                10,
            )
            .unwrap();
        assert_eq!(contacts.len(), 1);
        assert_eq!(contacts[0].id, contact);

        let (nodes, edges) = graph.get_subgraph(&scope, &client, 1).unwrap();
        assert_eq!(nodes.len(), 4);
        assert_eq!(edges.len(), 3);
        assert!(
            edges
                .iter()
                .any(|edge| edge.relation == Relation::InteractedWith)
        );
    }

    // ── Attribution and scoping ─────────────────────────────────

    #[test]
    fn foreign_nodes_are_invisible_across_every_read_path() {
        let (_tmp, graph, agent_a) = test_graph();
        let agent_b = agent("agent_b");

        let secret = graph
            .add_node(
                &agent_b,
                NodeType::Client,
                "Agent B client",
                "confidential client roster",
                &["confidential".into()],
                None,
            )
            .unwrap();
        let note = graph
            .add_node(
                &agent_b,
                NodeType::Interaction,
                "Agent B call",
                "confidential call notes",
                &["confidential".into()],
                None,
            )
            .unwrap();
        graph
            .add_edge(&agent_b, &secret, &note, Relation::InteractedWith)
            .unwrap();

        assert!(graph.get_node(&agent_a, &secret).unwrap().is_none());
        assert!(
            graph
                .query_by_tags(&agent_a, &["confidential".into()])
                .unwrap()
                .is_empty()
        );
        assert!(
            graph
                .query_by_similarity(&agent_a, "confidential", 10)
                .unwrap()
                .is_empty()
        );
        assert!(
            graph
                .query_by_type(&agent_a, NodeType::Client, 10)
                .unwrap()
                .is_empty()
        );
        assert!(graph.find_related(&agent_a, &secret).unwrap().is_empty());
        assert!(
            graph
                .find_outbound(&agent_a, &secret, 10)
                .unwrap()
                .is_empty()
        );
        assert!(graph.find_inbound(&agent_a, &note, 10).unwrap().is_empty());
        assert!(
            graph
                .find_outbound_by_relation_and_type(
                    &agent_a,
                    &secret,
                    Relation::InteractedWith,
                    NodeType::Interaction,
                    10,
                )
                .unwrap()
                .is_empty()
        );
        let (nodes, edges) = graph.get_subgraph(&agent_a, &secret, 3).unwrap();
        assert!(nodes.is_empty());
        assert!(edges.is_empty());

        let stats = graph.stats(&agent_a).unwrap();
        assert_eq!(stats.total_nodes, 0);
        assert_eq!(stats.total_edges, 0);
        assert!(stats.top_tags.is_empty());

        // The owning scope still sees everything.
        assert!(graph.get_node(&agent_b, &secret).unwrap().is_some());
        assert_eq!(graph.stats(&agent_b).unwrap().total_nodes, 2);
    }

    #[test]
    fn relate_refuses_foreign_endpoints_without_leaking_existence() {
        let (_tmp, graph, agent_a) = test_graph();
        let agent_b = agent("agent_b");

        let own = graph
            .add_node(&agent_a, NodeType::Pattern, "Mine", "Own node", &[], None)
            .unwrap();
        let foreign = graph
            .add_node(
                &agent_b,
                NodeType::Pattern,
                "Theirs",
                "Foreign node",
                &[],
                None,
            )
            .unwrap();

        let err = graph
            .add_edge(&agent_a, &own, &foreign, Relation::Uses)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("target node not found: {foreign}"),
            "foreign endpoints must read exactly like missing ones"
        );
        let err = graph
            .add_edge(&agent_a, &foreign, &own, Relation::Uses)
            .unwrap_err();
        assert_eq!(err.to_string(), format!("source node not found: {foreign}"));
    }

    #[test]
    fn legacy_rows_fail_closed_until_assigned_to_one_agent() {
        let (_tmp, graph, _unused) = test_graph();
        let agent_a = agent("agent_a");
        let agent_b = agent("agent_b");
        let admin = KnowledgeScope::unrestricted();

        // Unrestricted writes model unattributed pre-upgrade rows.
        let shared_a = graph
            .add_node(
                &admin,
                NodeType::Pattern,
                "Shared pattern",
                "legacy row",
                &["shared".into()],
                None,
            )
            .unwrap();
        let shared_b = graph
            .add_node(
                &admin,
                NodeType::Technology,
                "Shared tech",
                "legacy row",
                &["shared".into()],
                None,
            )
            .unwrap();

        graph
            .add_edge(&admin, &shared_a, &shared_b, Relation::Uses)
            .unwrap();
        for scope in [&agent_a, &agent_b] {
            assert!(graph.get_node(scope, &shared_a).unwrap().is_none());
            assert!(
                graph
                    .query_by_tags(scope, &["shared".into()])
                    .unwrap()
                    .is_empty()
            );
        }
        let err = graph.prepare_legacy_ownership(None).unwrap_err();
        assert!(err.to_string().contains("legacy_owner_agent"));

        assert_eq!(graph.prepare_legacy_ownership(Some("agent_a")).unwrap(), 3);
        let node = graph.get_node(&agent_a, &shared_a).unwrap().unwrap();
        assert_eq!(node.owner_agent.as_deref(), Some("agent_a"));
        assert!(graph.get_node(&agent_b, &shared_a).unwrap().is_none());
        assert_eq!(
            graph.find_outbound(&agent_a, &shared_a, 10).unwrap().len(),
            1
        );

        // The assigned graph behaves like any other private agent state.
        graph
            .add_edge(&agent_a, &shared_a, &shared_b, Relation::Uses)
            .unwrap();
        assert_eq!(
            graph.find_outbound(&agent_a, &shared_a, 10).unwrap().len(),
            1
        );
        assert!(
            graph
                .find_outbound(&agent_b, &shared_a, 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn read_allowlist_widens_reads_but_not_writes() {
        let (_tmp, graph, _unused) = test_graph();
        let agent_b = agent("agent_b");
        let agent_a = agent_reading_from("agent_a", &["agent_b"]);

        let agent_b_node = graph
            .add_node(
                &agent_b,
                NodeType::Decision,
                "Agent B decision",
                "shared with agent_a",
                &["ops".into()],
                None,
            )
            .unwrap();

        // Reads widen to the allowlisted sibling.
        assert!(graph.get_node(&agent_a, &agent_b_node).unwrap().is_some());
        assert_eq!(
            graph
                .query_by_similarity(&agent_a, "shared agent_a", 10)
                .unwrap()
                .len(),
            1
        );

        // Writes still stamp the caller, never the sibling.
        let agent_a_node = graph
            .add_node(
                &agent_a,
                NodeType::Pattern,
                "Agent A note",
                "annotation",
                &[],
                None,
            )
            .unwrap();
        let stored = graph.get_node(&agent_a, &agent_a_node).unwrap().unwrap();
        assert_eq!(stored.owner_agent.as_deref(), Some("agent_a"));

        // Agent A may annotate the shared node; agent_b does not see the
        // annotation edge and the allowlist is directional.
        graph
            .add_edge(&agent_a, &agent_a_node, &agent_b_node, Relation::AppliesTo)
            .unwrap();
        assert!(
            graph
                .find_inbound(&agent_b, &agent_b_node, 10)
                .unwrap()
                .is_empty()
        );
        assert!(graph.get_node(&agent_b, &agent_a_node).unwrap().is_none());
    }

    #[test]
    fn duplicate_edges_across_scopes_collapse_for_joint_readers() {
        let (_tmp, graph, _unused) = test_graph();
        let seed = agent("seed");
        let agent_a = agent_reading_from("agent_a", &["seed"]);
        let agent_b = agent_reading_from("agent_b", &["seed"]);
        let agent_c = agent_reading_from("agent_c", &["seed", "agent_a", "agent_b"]);

        let a = graph
            .add_node(&seed, NodeType::Pattern, "Seed A", "shared", &[], None)
            .unwrap();
        let b = graph
            .add_node(&seed, NodeType::Technology, "Seed B", "shared", &[], None)
            .unwrap();

        // Agent A and agent_b independently record the same relation; each
        // write is invisible to the other, so both rows exist.
        graph.add_edge(&agent_a, &a, &b, Relation::Uses).unwrap();
        graph.add_edge(&agent_b, &a, &b, Relation::Uses).unwrap();

        // A reader who sees both scopes gets the relation once.
        let neighbors = graph.find_outbound(&agent_c, &a, 10).unwrap();
        assert_eq!(neighbors.len(), 1);
        let related = graph.find_related(&agent_c, &a).unwrap();
        assert_eq!(related.len(), 1);
        let (_, edges) = graph.get_subgraph(&agent_c, &a, 1).unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(graph.stats(&agent_c).unwrap().total_edges, 1);

        // Re-adding an edge the caller can already see stays a no-op.
        graph.add_edge(&agent_a, &a, &b, Relation::Uses).unwrap();
        assert_eq!(graph.find_outbound(&agent_a, &a, 10).unwrap().len(), 1);
    }

    #[test]
    fn shared_edge_does_not_suppress_callers_owned_relation() {
        let (_tmp, graph, _unused) = test_graph();
        let agent_a = agent("agent_a");
        let agent_b_reading_a = agent_reading_from("agent_b", &["agent_a"]);
        let agent_a_reading_b = agent_reading_from("agent_a", &["agent_b"]);

        let from = graph
            .add_node(&agent_a, NodeType::Pattern, "Owned A", "mine", &[], None)
            .unwrap();
        let to = graph
            .add_node(&agent_a, NodeType::Technology, "Owned B", "mine", &[], None)
            .unwrap();
        graph
            .add_edge(&agent_b_reading_a, &from, &to, Relation::Uses)
            .unwrap();
        graph
            .add_edge(&agent_a_reading_b, &from, &to, Relation::Uses)
            .unwrap();

        assert_eq!(
            graph.find_outbound(&agent_a, &from, 10).unwrap().len(),
            1,
            "revoking the read grant must not erase the relation agent_a recorded"
        );
    }

    #[test]
    fn anchor_queries_require_a_scope_visible_seed_after_grant_revocation() {
        let (_tmp, graph, _unused) = test_graph();
        let agent_a = agent("agent_a");
        let agent_b = agent("agent_b");
        let agent_a_reading_b = agent_reading_from("agent_a", &["agent_b"]);

        let private_root = graph
            .add_node(
                &agent_b,
                NodeType::Pattern,
                "Formerly shared root",
                "private again",
                &[],
                None,
            )
            .unwrap();
        let visible_node = graph
            .add_node(
                &agent_a,
                NodeType::Technology,
                "Still visible",
                "owned",
                &[],
                None,
            )
            .unwrap();
        graph
            .add_edge(
                &agent_a_reading_b,
                &private_root,
                &visible_node,
                Relation::Uses,
            )
            .unwrap();
        graph
            .add_edge(
                &agent_a_reading_b,
                &visible_node,
                &private_root,
                Relation::AppliesTo,
            )
            .unwrap();

        assert!(
            graph
                .find_related(&agent_a, &private_root)
                .unwrap()
                .is_empty()
        );
        assert!(
            graph
                .find_outbound(&agent_a, &private_root, 10)
                .unwrap()
                .is_empty()
        );
        assert!(
            graph
                .find_inbound(&agent_a, &private_root, 10)
                .unwrap()
                .is_empty()
        );
        assert!(
            graph
                .find_outbound_by_relation_and_type(
                    &agent_a,
                    &private_root,
                    Relation::Uses,
                    NodeType::Technology,
                    10,
                )
                .unwrap()
                .is_empty()
        );
        assert!(
            graph
                .find_inbound_by_relation_and_type(
                    &agent_a,
                    &private_root,
                    Relation::AppliesTo,
                    NodeType::Technology,
                    10,
                )
                .unwrap()
                .is_empty()
        );

        let (nodes, edges) = graph.get_subgraph(&agent_a, &private_root, 1).unwrap();
        assert!(nodes.is_empty());
        assert!(edges.is_empty());
    }

    #[test]
    fn subgraph_traversal_does_not_bridge_through_foreign_regions() {
        let (_tmp, graph, _unused) = test_graph();
        let seed = agent("seed");
        let agent_a = agent_reading_from("agent_a", &["seed"]);
        let agent_b = agent_reading_from("agent_b", &["seed"]);

        // Layout: agent_a_node -> shared (agent_a's edge), and agent_b's own
        // chain shared -> agent_b_private (agent_b's edge).
        let agent_a_node = graph
            .add_node(
                &agent_a,
                NodeType::Pattern,
                "Agent A node",
                "mine",
                &[],
                None,
            )
            .unwrap();
        let shared = graph
            .add_node(&seed, NodeType::Technology, "Shared", "shared", &[], None)
            .unwrap();
        let agent_b_private = graph
            .add_node(
                &agent_b,
                NodeType::Client,
                "Agent B client",
                "private",
                &[],
                None,
            )
            .unwrap();
        graph
            .add_edge(&agent_a, &agent_a_node, &shared, Relation::Uses)
            .unwrap();
        graph
            .add_edge(&agent_b, &shared, &agent_b_private, Relation::AppliesTo)
            .unwrap();

        let (nodes, edges) = graph.get_subgraph(&agent_a, &agent_a_node, 5).unwrap();
        let ids: Vec<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
        assert!(ids.contains(&agent_a_node.as_str()));
        assert!(ids.contains(&shared.as_str()));
        assert!(
            !ids.contains(&agent_b_private.as_str()),
            "traversal must not cross into another agent's region"
        );
        assert_eq!(edges.len(), 1);

        // Agent B's walk from the shared node sees only agent_b's region.
        let (nodes, _) = graph.get_subgraph(&agent_b, &shared, 5).unwrap();
        let ids: Vec<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
        assert!(ids.contains(&agent_b_private.as_str()));
        assert!(!ids.contains(&agent_a_node.as_str()));
    }

    #[test]
    fn experts_from_foreign_scopes_stay_hidden() {
        let (_tmp, graph, agent_a) = test_graph();
        let agent_b = agent("agent_b");

        let expert = graph
            .add_node(
                &agent_b,
                NodeType::Expert,
                "Agent B expert",
                "expert",
                &[],
                None,
            )
            .unwrap();
        let pattern = graph
            .add_node(
                &agent_b,
                NodeType::Pattern,
                "Agent B pattern",
                "pattern",
                &["caching".into()],
                None,
            )
            .unwrap();
        graph
            .add_edge(&agent_b, &pattern, &expert, Relation::AuthoredBy)
            .unwrap();

        assert!(
            graph
                .find_experts(&agent_a, &["caching".into()])
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            graph
                .find_experts(&agent_b, &["caching".into()])
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn unrestricted_scope_sees_every_row() {
        let (_tmp, graph, agent_a) = test_graph();
        let agent_b = agent("agent_b");
        let admin = KnowledgeScope::unrestricted();

        graph
            .add_node(&agent_a, NodeType::Pattern, "R", "agent_a row", &[], None)
            .unwrap();
        graph
            .add_node(&agent_b, NodeType::Pattern, "S", "agent_b row", &[], None)
            .unwrap();

        let stats = graph.stats(&admin).unwrap();
        assert_eq!(stats.total_nodes, 2);
        assert_eq!(
            graph
                .query_by_type(&admin, NodeType::Pattern, 10)
                .unwrap()
                .len(),
            2
        );
    }

    // ── Migration ───────────────────────────────────────────────

    /// Build a database with the pre-attribution schema and some rows,
    /// exactly as v0.8.3 created it.
    fn legacy_database(db_path: &Path) -> (String, String) {
        let conn = Connection::open(db_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE nodes (
                id TEXT PRIMARY KEY,
                node_type TEXT NOT NULL,
                title TEXT NOT NULL,
                content TEXT NOT NULL,
                tags TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                source_project TEXT
             );
             CREATE TABLE edges (
                from_id TEXT NOT NULL,
                to_id TEXT NOT NULL,
                relation TEXT NOT NULL,
                PRIMARY KEY (from_id, to_id, relation),
                FOREIGN KEY (from_id) REFERENCES nodes(id) ON DELETE CASCADE,
                FOREIGN KEY (to_id) REFERENCES nodes(id) ON DELETE CASCADE
             );
             CREATE VIRTUAL TABLE nodes_fts USING fts5(
                title, content, tags, content='nodes', content_rowid='rowid'
             );
             CREATE TRIGGER nodes_ai AFTER INSERT ON nodes BEGIN
                INSERT INTO nodes_fts(rowid, title, content, tags)
                VALUES (new.rowid, new.title, new.content, new.tags);
             END;
             CREATE INDEX idx_edges_from ON edges(from_id);
             CREATE INDEX idx_edges_to ON edges(to_id);",
        )
        .unwrap();
        let now = Utc::now().to_rfc3339();
        let id_a = "legacy-node-a".to_string();
        let id_b = "legacy-node-b".to_string();
        for (id, title) in [(&id_a, "Legacy pattern"), (&id_b, "Legacy tech")] {
            conn.execute(
                "INSERT INTO nodes (id, node_type, title, content, tags, created_at, updated_at, source_project)
                 VALUES (?1, ?2, ?3, 'legacy content', 'legacy', ?4, ?4, NULL)",
                params![id, "pattern", title, now],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO edges (from_id, to_id, relation) VALUES (?1, ?2, 'uses')",
            params![id_a, id_b],
        )
        .unwrap();
        (id_a, id_b)
    }

    #[test]
    fn migration_assigns_legacy_rows_to_one_owner_and_is_idempotent() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("knowledge.db");
        let (id_a, id_b) = legacy_database(&db_path);

        let graph = KnowledgeGraph::new(&db_path, 1000).unwrap();
        let agent_a = agent("agent_a");

        assert!(graph.get_node(&agent_a, &id_a).unwrap().is_none());
        assert!(graph.prepare_legacy_ownership(None).is_err());
        assert_eq!(graph.prepare_legacy_ownership(Some("agent_a")).unwrap(), 3);

        // Legacy nodes and their edge survive and belong only to the selected
        // owner. FTS remains intact after attribution.
        let node = graph.get_node(&agent_a, &id_a).unwrap().unwrap();
        assert_eq!(node.owner_agent.as_deref(), Some("agent_a"));
        assert_eq!(node.title, "Legacy pattern");
        let neighbors = graph.find_outbound(&agent_a, &id_a, 10).unwrap();
        assert_eq!(neighbors.len(), 1);
        assert_eq!(neighbors[0].0.id, id_b);

        assert!(
            !graph
                .query_by_similarity(&agent_a, "legacy content", 10)
                .unwrap()
                .is_empty()
        );

        // New writes are attributed.
        let new_id = graph
            .add_node(&agent_a, NodeType::Lesson, "New", "new row", &[], None)
            .unwrap();
        assert_eq!(
            graph
                .get_node(&agent_a, &new_id)
                .unwrap()
                .unwrap()
                .owner_agent
                .as_deref(),
            Some("agent_a")
        );
        drop(graph);

        // Reopening (running the migration path again) changes nothing.
        let graph = KnowledgeGraph::new(&db_path, 1000).unwrap();
        assert_eq!(graph.prepare_legacy_ownership(None).unwrap(), 0);
        let stats = graph.stats(&agent("agent_b")).unwrap();
        assert_eq!(stats.total_nodes, 0);
        assert_eq!(stats.total_edges, 0);
        assert_eq!(graph.stats(&agent_a).unwrap().total_nodes, 3);
    }

    #[test]
    fn migrated_schema_preserves_old_insert_or_ignore_idempotency() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("knowledge.db");
        let (id_a, id_b) = legacy_database(&db_path);
        drop(KnowledgeGraph::new(&db_path, 1000).unwrap());

        // Simulate a downgraded pre-attribution binary: its insert omits the
        // owner column and relies on INSERT OR IGNORE for idempotency.
        let conn = Connection::open(&db_path).unwrap();
        for _ in 0..2 {
            conn.execute(
                "INSERT OR IGNORE INTO edges (from_id, to_id, relation) VALUES (?1, ?2, 'uses')",
                params![id_a, id_b],
            )
            .unwrap();
        }
        let count: usize = conn
            .query_row(
                "SELECT COUNT(*) FROM edges WHERE from_id = ?1 AND to_id = ?2 AND relation = 'uses'",
                params![id_a, id_b],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn rename_and_delete_follow_durable_owner_lifecycle() {
        let (_tmp, graph, _unused) = test_graph();
        let agent_a = agent("agent_a");
        let a = graph
            .add_node(&agent_a, NodeType::Pattern, "A", "owned", &[], None)
            .unwrap();
        let b = graph
            .add_node(&agent_a, NodeType::Technology, "B", "owned", &[], None)
            .unwrap();
        graph.add_edge(&agent_a, &a, &b, Relation::Uses).unwrap();

        assert_eq!(graph.rename_owner("agent_a", "renamed").unwrap(), 3);
        assert_eq!(graph.count_owner("agent_a").unwrap(), 0);
        assert_eq!(graph.count_owner("renamed").unwrap(), 3);
        assert!(graph.get_node(&agent("renamed"), &a).unwrap().is_some());
        assert!(graph.get_node(&agent_a, &a).unwrap().is_none());

        let export = graph.export_owner("renamed").unwrap();
        assert_eq!(export["nodes"].as_array().unwrap().len(), 2);
        assert_eq!(export["edges"].as_array().unwrap().len(), 1);
        assert_eq!(graph.purge_owner("renamed").unwrap(), 3);
        assert_eq!(graph.count_owner("renamed").unwrap(), 0);
    }

    #[test]
    fn owner_delete_archives_and_counts_affected_foreign_edges() {
        let (_tmp, graph, _unused) = test_graph();
        let alpha = agent("alpha");
        let beta = agent_reading_from("beta", &["alpha"]);
        let alpha_node = graph
            .add_node(
                &alpha,
                NodeType::Pattern,
                "Alpha",
                "shared endpoint",
                &[],
                None,
            )
            .unwrap();
        let beta_node = graph
            .add_node(
                &beta,
                NodeType::Technology,
                "Beta",
                "surviving endpoint",
                &[],
                None,
            )
            .unwrap();
        graph
            .add_edge(&beta, &beta_node, &alpha_node, Relation::Uses)
            .unwrap();

        let export = graph.export_owner("alpha").unwrap();
        assert_eq!(export["nodes"].as_array().unwrap().len(), 1);
        assert_eq!(export["edges"].as_array().unwrap().len(), 0);
        let affected = export["affected_foreign_edges"].as_array().unwrap();
        assert_eq!(affected.len(), 1);
        assert_eq!(affected[0]["owner_agent"], "beta");
        assert_eq!(affected[0]["from_id"], beta_node);
        assert_eq!(affected[0]["to_id"], alpha_node);

        let report = graph.purge_owner_with_report("alpha").unwrap();
        assert_eq!(report.owned_nodes, 1);
        assert_eq!(report.owned_edges, 0);
        assert_eq!(report.affected_foreign_edges, 1);
        assert_eq!(report.total(), 2);
        assert!(graph.get_node(&beta, &beta_node).unwrap().is_some());
        assert!(
            graph
                .find_outbound(&beta, &beta_node, 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn migrated_database_serves_concurrent_per_agent_connections() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("knowledge.db");
        legacy_database(&db_path);

        // Production opens one connection per agent onto the same file;
        // the second open must find the migration already applied.
        let graph_a = KnowledgeGraph::new(&db_path, 1000).unwrap();
        let graph_b = KnowledgeGraph::new(&db_path, 1000).unwrap();
        let agent_a = agent("agent_a");
        let agent_b = agent("agent_b");

        let agent_a_id = graph_a
            .add_node(&agent_a, NodeType::Pattern, "Agent A", "mine", &[], None)
            .unwrap();
        assert!(
            graph_b.get_node(&agent_b, &agent_a_id).unwrap().is_none(),
            "attribution must hold across separate connections to one file"
        );
        assert!(graph_b.get_node(&agent_a, &agent_a_id).unwrap().is_some());
    }
}
