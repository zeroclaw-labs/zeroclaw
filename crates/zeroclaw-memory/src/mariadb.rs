//! MariaDB/MySQL-backed memory implementation.
//!
//! Keyword-only: stores memory rows and answers `recall` with
//! case-insensitive substring matching (`LIKE`). It writes no embeddings and
//! calls no vector/ANN function, so `[memory] embedding_*`, `search_mode`, and
//! `vector_weight`/`keyword_weight` have no effect while this backend is
//! selected.
//!
//! Vector/semantic recall is not implemented; adding MariaDB `VECTOR`/HNSW
//! needs version gating (11.7 rolling, 11.8 LTS) and scope-aware retrieval.

use super::traits::{Memory, MemoryCategory, MemoryEntry, normalize_recent_recall_query};
use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::Utc;
use mysql::prelude::Queryable;
use mysql::{Opts, OptsBuilder, Params, Pool, SslOpts, TxOpts, Value, params};
use std::collections::HashMap;
use std::time::Duration;
use uuid::Uuid;

/// Maximum allowed connect timeout (seconds) to avoid unreasonable waits.
const MARIADB_CONNECT_TIMEOUT_CAP_SECS: u64 = 300;

/// MariaDB/MySQL-backed persistent memory.
///
/// CRUD is parameterized; identifiers (database/table) are validated and
/// quoted because they cannot be bound as values.
pub struct MariadbMemory {
    alias: String,
    pool: Pool,
    qualified_table: String,
    qualified_agents: String,
}

impl MariadbMemory {
    pub fn new(
        alias: &str,
        db_url: &str,
        schema: &str,
        table: &str,
        connect_timeout_secs: Option<u64>,
        tls: bool,
    ) -> Result<Self> {
        validate_identifier(table, "storage table")?;
        let schema = normalize_schema(schema);
        if let Some(schema_name) = schema.as_deref() {
            validate_identifier(schema_name, "storage schema")?;
        }

        let schema_ident = schema.as_deref().map(quote_identifier);
        let table_ident = quote_identifier(table);
        let qualified_table = match schema_ident.as_deref() {
            Some(schema_name) => format!("{schema_name}.{table_ident}"),
            None => table_ident,
        };
        let qualified_agents = match schema_ident.as_deref() {
            Some(schema_name) => format!("{schema_name}.{}", quote_identifier("agents")),
            None => quote_identifier("agents"),
        };

        let pool = Self::initialize_pool(
            db_url,
            connect_timeout_secs,
            tls,
            schema.as_deref(),
            &qualified_table,
            &qualified_agents,
        )?;

        Ok(Self {
            alias: alias.to_string(),
            pool,
            qualified_table,
            qualified_agents,
        })
    }

    fn initialize_pool(
        db_url: &str,
        connect_timeout_secs: Option<u64>,
        tls: bool,
        schema: Option<&str>,
        qualified_table: &str,
        qualified_agents: &str,
    ) -> Result<Pool> {
        let db_url = db_url.to_string();
        let schema = schema.map(str::to_string);
        let qualified_table = qualified_table.to_string();
        let qualified_agents = qualified_agents.to_string();

        // Pool construction and schema bootstrap are blocking. Run them on a
        // plain OS thread so constructing the backend from inside a Tokio
        // runtime cannot block a worker or deadlock on the runtime.
        let init_handle = std::thread::Builder::new()
            .name("mariadb-memory-init".to_string())
            .spawn(move || -> Result<Pool> {
                let mut builder = OptsBuilder::from_opts(
                    Opts::from_url(&db_url).context("invalid MariaDB connection URL")?,
                );

                if let Some(timeout_secs) = connect_timeout_secs {
                    let bounded = timeout_secs.min(MARIADB_CONNECT_TIMEOUT_CAP_SECS);
                    builder = builder.tcp_connect_timeout(Some(Duration::from_secs(bounded)));
                }

                if tls {
                    builder = builder.ssl_opts(Some(SslOpts::default()));
                }

                let pool = Pool::new(builder).context("failed to create MariaDB pool")?;
                let mut conn = pool
                    .get_conn()
                    .context("failed to connect to MariaDB memory backend")?;
                Self::init_schema(
                    &mut conn,
                    schema.as_deref(),
                    &qualified_table,
                    &qualified_agents,
                )?;
                drop(conn);
                Ok(pool)
            })
            .context("failed to spawn MariaDB initializer thread")?;

        init_handle.join().map_err(|_| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                "MariaDB initializer thread panicked"
            );
            anyhow::Error::msg("MariaDB initializer thread panicked")
        })?
    }

    fn init_schema(
        conn: &mut mysql::PooledConn,
        schema: Option<&str>,
        qualified_table: &str,
        qualified_agents: &str,
    ) -> Result<()> {
        if let Some(schema_name) = schema {
            let create_schema = format!(
                "CREATE DATABASE IF NOT EXISTS {}",
                quote_identifier(schema_name)
            );
            conn.query_drop(create_schema)?;
        }

        conn.query_drop(format!(
            "
            CREATE TABLE IF NOT EXISTS {qualified_agents} (
                id VARCHAR(64) NOT NULL PRIMARY KEY,
                alias VARCHAR(255) NOT NULL,
                created_at VARCHAR(40) NOT NULL,
                UNIQUE KEY uq_agents_alias (alias)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci
            "
        ))?;

        conn.query_drop(format!(
            "
            CREATE TABLE IF NOT EXISTS {qualified_table} (
                id VARCHAR(64) NOT NULL PRIMARY KEY,
                `key` VARCHAR(255) NOT NULL,
                content LONGTEXT NOT NULL,
                category VARCHAR(64) NOT NULL,
                created_at VARCHAR(40) NOT NULL,
                updated_at VARCHAR(40) NOT NULL,
                session_id VARCHAR(255) NULL,
                agent_id VARCHAR(64) NULL,
                namespace VARCHAR(255) NOT NULL DEFAULT 'default',
                importance DOUBLE NULL,
                superseded_by VARCHAR(64) NULL,
                pinned TINYINT(1) NOT NULL DEFAULT 0,
                tenant_id VARCHAR(255) NULL,
                kind VARCHAR(32) NULL,
                principal_id VARCHAR(255) NULL,
                UNIQUE KEY uq_memories_agent_key (agent_id, `key`),
                KEY idx_memories_key (`key`),
                KEY idx_memories_category (category),
                KEY idx_memories_session_id (session_id),
                KEY idx_memories_updated_at (updated_at),
                KEY idx_memories_namespace (namespace)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci
            "
        ))?;

        // Upgrade the pre-reset `dev`-line schema (PR #2800) in place when an
        // operator already has a MariaDB memory table. Fresh installs already
        // have every column, so each ALTER is a no-op. The `IF [NOT] EXISTS`
        // DDL used here is MariaDB syntax; fresh MySQL schemas are complete
        // from CREATE TABLE above, so MySQL only skips this legacy path.
        let version: Option<String> = conn.query_first("SELECT VERSION()")?;
        let is_mariadb = version
            .as_deref()
            .is_some_and(|value| value.to_ascii_lowercase().contains("mariadb"));
        if is_mariadb {
            for alter in [
                "ADD COLUMN IF NOT EXISTS agent_id VARCHAR(64) NULL",
                "ADD COLUMN IF NOT EXISTS namespace VARCHAR(255) NOT NULL DEFAULT 'default'",
                "ADD COLUMN IF NOT EXISTS importance DOUBLE NULL",
                "ADD COLUMN IF NOT EXISTS superseded_by VARCHAR(64) NULL",
                "ADD COLUMN IF NOT EXISTS pinned TINYINT(1) NOT NULL DEFAULT 0",
                "ADD COLUMN IF NOT EXISTS tenant_id VARCHAR(255) NULL",
                "ADD COLUMN IF NOT EXISTS kind VARCHAR(32) NULL",
                "ADD COLUMN IF NOT EXISTS principal_id VARCHAR(255) NULL",
            ] {
                conn.query_drop(format!("ALTER TABLE {qualified_table} {alter}"))?;
            }
            // The old schema enforced one row per `key` globally. Composite
            // `(agent_id, key)` uniqueness replaces it so two agents can own
            // the same key. `IF EXISTS` keeps fresh installs (no old index)
            // working.
            conn.query_drop(format!(
                "ALTER TABLE {qualified_table} DROP INDEX IF EXISTS `key`"
            ))?;
            for create_index in [
                format!(
                    "CREATE UNIQUE INDEX IF NOT EXISTS uq_memories_agent_key \
                     ON {qualified_table} (agent_id, `key`)"
                ),
                format!("CREATE INDEX IF NOT EXISTS idx_memories_key ON {qualified_table} (`key`)"),
                format!(
                    "CREATE INDEX IF NOT EXISTS idx_memories_namespace \
                     ON {qualified_table} (namespace)"
                ),
            ] {
                conn.query_drop(create_index)?;
            }
        }

        let now = Utc::now().to_rfc3339();
        conn.exec_drop(
            format!(
                "INSERT INTO {qualified_agents} (id, alias, created_at) \
                 VALUES (:id, 'default', :created_at) \
                 ON DUPLICATE KEY UPDATE alias = VALUES(alias)"
            ),
            params! {
                "id" => Uuid::new_v4().to_string(),
                "created_at" => now,
            },
        )?;

        Ok(())
    }

    fn category_to_str(category: &MemoryCategory) -> String {
        match category {
            MemoryCategory::Core => "core".to_string(),
            MemoryCategory::Daily => "daily".to_string(),
            MemoryCategory::Conversation => "conversation".to_string(),
            MemoryCategory::Custom(name) => name.clone(),
        }
    }

    fn parse_category(value: &str) -> MemoryCategory {
        match value {
            "core" => MemoryCategory::Core,
            "daily" => MemoryCategory::Daily,
            "conversation" => MemoryCategory::Conversation,
            other => MemoryCategory::Custom(other.to_string()),
        }
    }

    /// Projection shared by every read path.
    ///
    /// Column order is part of `row_to_entry`'s contract; keep the two in
    /// sync. `score` is supplied by each caller (`NULL` for plain reads).
    fn select_columns(score_expr: &str) -> String {
        format!(
            "m.id, m.`key`, m.content, m.category, m.created_at, m.session_id, \
             {score_expr} AS score, m.namespace, m.importance, m.agent_id, \
             a.alias AS agent_alias"
        )
    }

    fn row_to_entry(row: mysql::Row) -> Result<MemoryEntry> {
        // `Row::get::<T>` calls `from_value::<T>`, which panics when a SQL NULL
        // is converted to a non-Option type. Read nullable columns through
        // `Option<T>` and flatten the row-presence wrapper instead.
        let timestamp: String = row
            .get::<Option<String>, _>(4)
            .flatten()
            .context("missing created_at column in memory row")?;
        let namespace: Option<String> = row.get::<Option<String>, _>(7).flatten();
        Ok(MemoryEntry {
            principal_id: None,
            id: row
                .get::<Option<String>, _>(0)
                .flatten()
                .context("missing id column in memory row")?,
            key: row
                .get::<Option<String>, _>(1)
                .flatten()
                .context("missing key column in memory row")?,
            content: row
                .get::<Option<String>, _>(2)
                .flatten()
                .context("missing content column in memory row")?,
            category: Self::parse_category(
                &row.get::<Option<String>, _>(3)
                    .flatten()
                    .context("missing category column in memory row")?,
            ),
            timestamp,
            session_id: row.get::<Option<String>, _>(5).flatten(),
            score: row.get::<Option<f64>, _>(6).flatten(),
            namespace: namespace.unwrap_or_else(|| "default".to_string()),
            importance: row.get::<Option<f64>, _>(8).flatten(),
            superseded_by: None,
            kind: None,
            pinned: false,
            tenant_id: None,
            agent_alias: row.get::<Option<String>, _>(10).flatten(),
            agent_id: row.get::<Option<String>, _>(9).flatten(),
        })
    }

    async fn recall_inner(
        &self,
        allowed_agent_ids: Option<&[&str]>,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let pool = self.pool.clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let query = normalize_recent_recall_query(query).trim().to_string();
        let session_id = session_id.map(str::to_string);
        let since = since.map(str::to_string);
        let until = until.map(str::to_string);
        let allowed: Vec<String> = allowed_agent_ids
            .map(|ids| ids.iter().map(|id| (*id).to_string()).collect())
            .unwrap_or_default();

        tokio::task::spawn_blocking(move || -> Result<Vec<MemoryEntry>> {
            let mut conn = pool.get_conn()?;
            let score_expr = "
                CAST(
                  CASE WHEN :query = '' THEN 0.0 ELSE
                    (CASE WHEN LOWER(m.`key`) LIKE CONCAT('%', LOWER(:query), '%') THEN 2.0 ELSE 0.0 END +
                     CASE WHEN LOWER(m.content) LIKE CONCAT('%', LOWER(:query), '%') THEN 1.0 ELSE 0.0 END)
                  END
                AS DOUBLE)";
            let mut sql = format!(
                "SELECT {} FROM {qualified_table} m \
                 LEFT JOIN {qualified_agents} a ON a.id = m.agent_id \
                 WHERE (:query = '' OR \
                        LOWER(m.`key`) LIKE CONCAT('%', LOWER(:query), '%') OR \
                        LOWER(m.content) LIKE CONCAT('%', LOWER(:query), '%'))",
                Self::select_columns(score_expr)
            );
            let mut values: HashMap<Vec<u8>, Value> = HashMap::new();
            values.insert(b"query".to_vec(), Value::from(query));

            if let Some(sid) = session_id {
                sql.push_str(" AND m.session_id = :session_id");
                values.insert(b"session_id".to_vec(), Value::from(sid));
            }
            if let Some(since) = since {
                sql.push_str(" AND m.created_at >= :since");
                values.insert(b"since".to_vec(), Value::from(since));
            }
            if let Some(until) = until {
                sql.push_str(" AND m.created_at <= :until");
                values.insert(b"until".to_vec(), Value::from(until));
            }
            if !allowed.is_empty() {
                let placeholders = allowed
                    .iter()
                    .enumerate()
                    .map(|(index, agent_id)| {
                        let name = format!("agent_{index}");
                        values.insert(name.as_bytes().to_vec(), Value::from(agent_id.clone()));
                        format!(":{name}")
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                sql.push_str(&format!(" AND m.agent_id IN ({placeholders})"));
            }

            #[allow(clippy::cast_possible_wrap)]
            let limit_i64 = limit as i64;
            sql.push_str(" ORDER BY score DESC, m.updated_at DESC LIMIT :limit");
            values.insert(b"limit".to_vec(), Value::from(limit_i64));

            let rows: Vec<mysql::Row> = conn.exec(sql, Params::Named(values))?;
            rows.into_iter()
                .map(Self::row_to_entry)
                .collect::<Result<Vec<MemoryEntry>>>()
        })
        .await?
    }
}

fn normalize_schema(schema: &str) -> Option<String> {
    let trimmed = schema.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("public") {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn validate_identifier(value: &str, field_name: &str) -> Result<()> {
    if value.is_empty() {
        anyhow::bail!("{field_name} must not be empty");
    }

    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        anyhow::bail!("{field_name} must not be empty");
    };

    if !(first.is_ascii_alphabetic() || first == '_') {
        anyhow::bail!("{field_name} must start with an ASCII letter or underscore; got '{value}'");
    }

    if !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
        anyhow::bail!(
            "{field_name} can only contain ASCII letters, numbers, and underscores; got '{value}'"
        );
    }

    Ok(())
}

fn quote_identifier(value: &str) -> String {
    format!("`{value}`")
}

#[async_trait]
impl Memory for MariadbMemory {
    fn name(&self) -> &str {
        "mariadb"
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

    async fn recall(
        &self,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        self.recall_inner(None, query, limit, session_id, since, until)
            .await
    }

    async fn get(&self, key: &str) -> Result<Option<MemoryEntry>> {
        let pool = self.pool.clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let key = key.to_string();

        tokio::task::spawn_blocking(move || -> Result<Option<MemoryEntry>> {
            let mut conn = pool.get_conn()?;
            let sql = format!(
                "SELECT {} FROM {qualified_table} m \
                 LEFT JOIN {qualified_agents} a ON a.id = m.agent_id \
                 WHERE m.`key` = :key \
                 ORDER BY m.updated_at DESC LIMIT 1",
                Self::select_columns("CAST(NULL AS DOUBLE)")
            );
            let row: Option<mysql::Row> = conn.exec_first(sql, params! { "key" => key })?;
            row.map(Self::row_to_entry).transpose()
        })
        .await?
    }

    async fn get_for_agent(&self, key: &str, agent_id: &str) -> Result<Option<MemoryEntry>> {
        let pool = self.pool.clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let key = key.to_string();
        let agent_id = agent_id.to_string();

        tokio::task::spawn_blocking(move || -> Result<Option<MemoryEntry>> {
            let mut conn = pool.get_conn()?;
            let sql = format!(
                "SELECT {} FROM {qualified_table} m \
                 LEFT JOIN {qualified_agents} a ON a.id = m.agent_id \
                 WHERE m.`key` = :key AND m.agent_id = :agent_id \
                 LIMIT 1",
                Self::select_columns("CAST(NULL AS DOUBLE)")
            );
            let row: Option<mysql::Row> =
                conn.exec_first(sql, params! { "key" => key, "agent_id" => agent_id })?;
            row.map(Self::row_to_entry).transpose()
        })
        .await?
    }

    async fn list(
        &self,
        category: Option<&MemoryCategory>,
        session_id: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        let pool = self.pool.clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let category = category.map(Self::category_to_str);
        let session_id = session_id.map(str::to_string);

        tokio::task::spawn_blocking(move || -> Result<Vec<MemoryEntry>> {
            let mut conn = pool.get_conn()?;
            let sql = format!(
                "SELECT {} FROM {qualified_table} m \
                 LEFT JOIN {qualified_agents} a ON a.id = m.agent_id \
                 WHERE (:category IS NULL OR m.category = :category) \
                   AND (:session_id IS NULL OR m.session_id = :session_id) \
                 ORDER BY m.updated_at DESC",
                Self::select_columns("CAST(NULL AS DOUBLE)")
            );
            let rows: Vec<mysql::Row> = conn.exec(
                sql,
                params! {
                    "category" => category,
                    "session_id" => session_id,
                },
            )?;
            rows.into_iter()
                .map(Self::row_to_entry)
                .collect::<Result<Vec<MemoryEntry>>>()
        })
        .await?
    }

    async fn forget(&self, key: &str) -> Result<bool> {
        let pool = self.pool.clone();
        let qualified_table = self.qualified_table.clone();
        let key = key.to_string();

        tokio::task::spawn_blocking(move || -> Result<bool> {
            let mut conn = pool.get_conn()?;
            conn.exec_drop(
                format!("DELETE FROM {qualified_table} WHERE `key` = :key"),
                params! { "key" => key },
            )?;
            Ok(conn.affected_rows() > 0)
        })
        .await?
    }

    async fn forget_for_agent(&self, key: &str, agent_id: &str) -> Result<bool> {
        let pool = self.pool.clone();
        let qualified_table = self.qualified_table.clone();
        let key = key.to_string();
        let agent_id = agent_id.to_string();

        tokio::task::spawn_blocking(move || -> Result<bool> {
            let mut conn = pool.get_conn()?;
            conn.exec_drop(
                format!(
                    "DELETE FROM {qualified_table} WHERE `key` = :key AND agent_id = :agent_id"
                ),
                params! { "key" => key, "agent_id" => agent_id },
            )?;
            Ok(conn.affected_rows() > 0)
        })
        .await?
    }

    async fn purge_namespace(&self, namespace: &str) -> Result<usize> {
        let pool = self.pool.clone();
        let qualified_table = self.qualified_table.clone();
        let namespace = namespace.to_string();

        tokio::task::spawn_blocking(move || -> Result<usize> {
            let mut conn = pool.get_conn()?;
            conn.exec_drop(
                format!("DELETE FROM {qualified_table} WHERE namespace = :namespace"),
                params! { "namespace" => namespace },
            )?;
            usize::try_from(conn.affected_rows())
                .context("MariaDB returned an oversized delete count")
        })
        .await?
    }

    async fn purge_session(&self, session_id: &str) -> Result<usize> {
        let pool = self.pool.clone();
        let qualified_table = self.qualified_table.clone();
        let session_id = session_id.to_string();

        tokio::task::spawn_blocking(move || -> Result<usize> {
            let mut conn = pool.get_conn()?;
            conn.exec_drop(
                format!("DELETE FROM {qualified_table} WHERE session_id = :session_id"),
                params! { "session_id" => session_id },
            )?;
            usize::try_from(conn.affected_rows())
                .context("MariaDB returned an oversized delete count")
        })
        .await?
    }

    async fn purge_session_for_agent(&self, session_id: &str, agent_id: &str) -> Result<usize> {
        let pool = self.pool.clone();
        let qualified_table = self.qualified_table.clone();
        let session_id = session_id.to_string();
        let agent_id = agent_id.to_string();

        tokio::task::spawn_blocking(move || -> Result<usize> {
            let mut conn = pool.get_conn()?;
            conn.exec_drop(
                format!(
                    "DELETE FROM {qualified_table} \
                     WHERE session_id = :session_id AND agent_id = :agent_id"
                ),
                params! { "session_id" => session_id, "agent_id" => agent_id },
            )?;
            usize::try_from(conn.affected_rows())
                .context("MariaDB returned an oversized delete count")
        })
        .await?
    }

    async fn purge_agent(&self, agent_alias: &str) -> Result<usize> {
        let pool = self.pool.clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let alias = agent_alias.to_string();

        tokio::task::spawn_blocking(move || -> Result<usize> {
            let mut conn = pool.get_conn()?;
            conn.exec_drop(
                format!(
                    "DELETE FROM {qualified_table} \
                     WHERE agent_id = (SELECT id FROM {qualified_agents} WHERE alias = :alias)"
                ),
                params! { "alias" => alias },
            )?;
            usize::try_from(conn.affected_rows())
                .context("MariaDB returned an oversized delete count")
        })
        .await?
    }

    async fn export_agent(&self, agent_alias: &str) -> Result<Vec<MemoryEntry>> {
        let pool = self.pool.clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let alias = agent_alias.to_string();

        tokio::task::spawn_blocking(move || -> Result<Vec<MemoryEntry>> {
            let mut conn = pool.get_conn()?;
            let sql = format!(
                "SELECT {} FROM {qualified_table} m \
                 LEFT JOIN {qualified_agents} a ON a.id = m.agent_id \
                 WHERE m.agent_id = (SELECT id FROM {qualified_agents} WHERE alias = :alias) \
                 ORDER BY m.created_at ASC",
                Self::select_columns("CAST(NULL AS DOUBLE)")
            );
            let rows: Vec<mysql::Row> = conn.exec(sql, params! { "alias" => alias })?;
            rows.into_iter()
                .map(Self::row_to_entry)
                .collect::<Result<Vec<MemoryEntry>>>()
        })
        .await?
    }

    async fn rename_agent(&self, from: &str, to: &str) -> Result<usize> {
        let pool = self.pool.clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let from = from.to_string();
        let to = to.to_string();

        tokio::task::spawn_blocking(move || -> Result<usize> {
            let mut conn = pool.get_conn()?;
            let mut tx = conn.start_transaction(TxOpts::default())?;
            let to_rows: Option<i64> = tx.exec_first(
                format!(
                    "SELECT COUNT(*) FROM {qualified_table} \
                 WHERE agent_id = (SELECT id FROM {qualified_agents} WHERE alias = :to)"
                ),
                params! { "to" => to.clone() },
            )?;
            if to_rows.unwrap_or(0) > 0 {
                anyhow::bail!(
                    "cannot rename agent memory to `{to}`: an existing memory store under that \
                     alias has {} row(s); refusing to merge",
                    to_rows.unwrap_or(0)
                );
            }
            tx.exec_drop(
                format!("DELETE FROM {qualified_agents} WHERE alias = :to"),
                params! { "to" => to.clone() },
            )?;
            tx.exec_drop(
                format!("UPDATE {qualified_agents} SET alias = :to WHERE alias = :from"),
                params! { "from" => from, "to" => to },
            )?;
            let updated = usize::try_from(tx.affected_rows())
                .context("MariaDB returned an oversized update count")?;
            tx.commit()?;
            Ok(updated)
        })
        .await?
    }

    async fn count_agent(&self, agent_alias: &str) -> Result<usize> {
        let pool = self.pool.clone();
        let qualified_agents = self.qualified_agents.clone();
        let alias = agent_alias.to_string();

        tokio::task::spawn_blocking(move || -> Result<usize> {
            let mut conn = pool.get_conn()?;
            let count: Option<i64> = conn.exec_first(
                format!("SELECT COUNT(*) FROM {qualified_agents} WHERE alias = :alias"),
                params! { "alias" => alias },
            )?;
            usize::try_from(count.unwrap_or(0)).context("MariaDB returned an oversized agent count")
        })
        .await?
    }

    async fn count(&self) -> Result<usize> {
        let pool = self.pool.clone();
        let qualified_table = self.qualified_table.clone();

        tokio::task::spawn_blocking(move || -> Result<usize> {
            let mut conn = pool.get_conn()?;
            let count: Option<i64> =
                conn.query_first(format!("SELECT COUNT(*) FROM {qualified_table}"))?;
            usize::try_from(count.unwrap_or(0)).context("MariaDB returned a negative memory count")
        })
        .await?
    }

    async fn health_check(&self) -> bool {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || -> bool {
            match pool.get_conn() {
                Ok(mut conn) => conn.query_drop("SELECT 1").is_ok(),
                Err(_) => false,
            }
        })
        .await
        .unwrap_or(false)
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
        let pool = self.pool.clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let key = key.to_string();
        let content = content.to_string();
        let category = Self::category_to_str(&category);
        let session_id = session_id.map(str::to_string);
        let namespace = namespace.map(str::to_string);
        let agent_id = agent_id.map(str::to_string);

        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut conn = pool.get_conn()?;
            let now = Utc::now().to_rfc3339();
            let sql = format!(
                "INSERT INTO {qualified_table} \
                    (id, `key`, content, category, created_at, updated_at, session_id, \
                     agent_id, namespace, importance) \
                 VALUES \
                    (:id, :key, :content, :category, :created_at, :updated_at, :session_id, \
                     COALESCE(:agent_id, \
                              (SELECT id FROM {qualified_agents} WHERE alias = 'default' LIMIT 1)), \
                     COALESCE(:namespace, 'default'), :importance) \
                 ON DUPLICATE KEY UPDATE \
                    content = VALUES(content), \
                    category = VALUES(category), \
                    updated_at = VALUES(updated_at), \
                    session_id = VALUES(session_id), \
                    namespace = VALUES(namespace), \
                    importance = VALUES(importance)"
            );
            conn.exec_drop(
                sql,
                params! {
                    "id" => Uuid::new_v4().to_string(),
                    "key" => key,
                    "content" => content,
                    "category" => category,
                    "created_at" => now.clone(),
                    "updated_at" => now,
                    "session_id" => session_id,
                    "agent_id" => agent_id,
                    "namespace" => namespace,
                    "importance" => importance,
                },
            )?;
            Ok(())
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
    ) -> Result<Vec<MemoryEntry>> {
        // Empty allowlist means "no agent filter"; the live runtime always
        // includes the bound agent's UUID.
        let allowed = (!allowed_agent_ids.is_empty()).then_some(allowed_agent_ids);
        self.recall_inner(allowed, query, limit, session_id, since, until)
            .await
    }

    async fn ensure_agent_uuid(&self, alias: &str) -> Result<String> {
        let pool = self.pool.clone();
        let qualified_agents = self.qualified_agents.clone();
        let alias = alias.to_string();

        tokio::task::spawn_blocking(move || -> Result<String> {
            let mut conn = pool.get_conn()?;
            let now = Utc::now().to_rfc3339();
            conn.exec_drop(
                format!(
                    "INSERT INTO {qualified_agents} (id, alias, created_at) \
                     VALUES (:id, :alias, :created_at) \
                     ON DUPLICATE KEY UPDATE alias = VALUES(alias)"
                ),
                params! {
                    "id" => Uuid::new_v4().to_string(),
                    "alias" => alias.clone(),
                    "created_at" => now,
                },
            )?;
            let id: Option<String> = conn.exec_first(
                format!("SELECT id FROM {qualified_agents} WHERE alias = :alias LIMIT 1"),
                params! { "alias" => alias },
            )?;
            id.context("agent row disappeared immediately after insert")
        })
        .await?
    }
}

impl ::zeroclaw_api::attribution::Attributable for MariadbMemory {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Memory(::zeroclaw_api::attribution::MemoryKind::Mariadb)
    }

    fn alias(&self) -> &str {
        &self.alias
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_identifiers_pass_validation() {
        assert!(validate_identifier("memories", "table").is_ok());
        assert!(validate_identifier("_memories_01", "table").is_ok());
    }

    #[test]
    fn invalid_identifiers_are_rejected() {
        assert!(validate_identifier("", "schema").is_err());
        assert!(validate_identifier("1bad", "schema").is_err());
        assert!(validate_identifier("bad-name", "table").is_err());
        assert!(validate_identifier("bad`name", "table").is_err());
    }

    #[test]
    fn parse_category_maps_known_and_custom_values() {
        assert_eq!(MariadbMemory::parse_category("core"), MemoryCategory::Core);
        assert_eq!(
            MariadbMemory::parse_category("daily"),
            MemoryCategory::Daily
        );
        assert_eq!(
            MariadbMemory::parse_category("conversation"),
            MemoryCategory::Conversation
        );
        assert_eq!(
            MariadbMemory::parse_category("custom_notes"),
            MemoryCategory::Custom("custom_notes".into())
        );
    }

    #[test]
    fn normalize_schema_handles_postgres_default() {
        assert!(normalize_schema("").is_none());
        assert!(normalize_schema("public").is_none());
        assert!(normalize_schema("PUBLIC").is_none());
        assert_eq!(normalize_schema("zeroclaw"), Some("zeroclaw".into()));
    }

    #[test]
    fn select_columns_keeps_row_to_entry_order() {
        let columns = MariadbMemory::select_columns("CAST(NULL AS DOUBLE)");
        let expected = [
            "m.id",
            "m.`key`",
            "m.content",
            "m.category",
            "m.created_at",
            "m.session_id",
            "CAST(NULL AS DOUBLE) AS score",
            "m.namespace",
            "m.importance",
            "m.agent_id",
            "a.alias AS agent_alias",
        ];
        let mut cursor = 0;
        for (index, column) in expected.iter().enumerate() {
            let position = columns.find(column).unwrap_or_else(|| {
                panic!("projection is missing column {index} (`{column}`): {columns}")
            });
            assert!(
                position >= cursor,
                "projection column {index} (`{column}`) is out of order: {columns}"
            );
            cursor = position + column.len();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn new_does_not_panic_inside_tokio_runtime() {
        let outcome = std::panic::catch_unwind(|| {
            MariadbMemory::new(
                "test",
                "mysql://zeroclaw:password@127.0.0.1:1/zeroclaw",
                "",
                "memories",
                Some(1),
                false,
            )
        });

        assert!(outcome.is_ok(), "MariadbMemory::new should not panic");
        assert!(
            outcome.unwrap().is_err(),
            "MariadbMemory::new should return a connect error for an unreachable endpoint"
        );
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_MARIADB_URL"]
    fn mariadb_backend_round_trip_uses_isolated_database() {
        let db_url = std::env::var("ZEROCLAW_TEST_MARIADB_URL")
            .expect("set ZEROCLAW_TEST_MARIADB_URL to run ignored MariaDB tests");
        let schema = format!("zc_mem_test_{}", Uuid::new_v4().simple());

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            let memory = MariadbMemory::new("ci", &db_url, &schema, "memories", Some(5), false)
                .expect("should initialize MariaDB memory backend");

            memory
                .store(
                    "ci_key",
                    "MariaDB CI value",
                    MemoryCategory::Core,
                    Some("ci_session"),
                )
                .await
                .unwrap();
            let stored = memory.get("ci_key").await.unwrap().unwrap();
            assert_eq!(stored.content, "MariaDB CI value");
            assert_eq!(stored.namespace, "default");
            assert_eq!(memory.count().await.unwrap(), 1);
            assert!(memory.health_check().await);

            let recalled = memory.recall("mariadb", 5, None, None, None).await.unwrap();
            assert_eq!(recalled.len(), 1);
            assert_eq!(recalled[0].key, "ci_key");

            // Empty, whitespace-only, and "*" queries return recent rows.
            for query in ["", "   ", "*"] {
                let recent = memory.recall(query, 10, None, None, None).await.unwrap();
                assert!(
                    recent.iter().any(|entry| entry.key == "ci_key"),
                    "query {query:?} should return recent rows"
                );
            }
            let in_range = memory
                .recall(
                    "mariadb",
                    5,
                    None,
                    Some("2000-01-01T00:00:00+00:00"),
                    Some("2100-01-01T00:00:00+00:00"),
                )
                .await
                .unwrap();
            assert_eq!(in_range.len(), 1);
            let out_of_range = memory
                .recall("mariadb", 5, None, Some("2100-01-01T00:00:00+00:00"), None)
                .await
                .unwrap();
            assert!(out_of_range.is_empty());

            let core = memory
                .list(Some(&MemoryCategory::Core), None)
                .await
                .unwrap();
            assert!(core.iter().any(|entry| entry.key == "ci_key"));
            let session_rows = memory.list(None, Some("ci_session")).await.unwrap();
            assert_eq!(session_rows.len(), 1);

            // Key matches outrank content matches.
            memory
                .store("scoringtoken", "body", MemoryCategory::Core, None)
                .await
                .unwrap();
            memory
                .store(
                    "other_key",
                    "contains scoringtoken",
                    MemoryCategory::Core,
                    None,
                )
                .await
                .unwrap();
            let scored = memory
                .recall("scoringtoken", 5, None, None, None)
                .await
                .unwrap();
            assert_eq!(scored[0].key, "scoringtoken");

            // Agent attribution: two agents may own the same key.
            let alpha = memory.ensure_agent_uuid("alpha").await.unwrap();
            let beta = memory.ensure_agent_uuid("beta").await.unwrap();
            assert_ne!(alpha, beta);
            assert_eq!(
                memory.ensure_agent_uuid("alpha").await.unwrap(),
                alpha,
                "ensure_agent_uuid must be idempotent"
            );
            memory
                .store_with_agent(
                    "shared_key",
                    "alpha value",
                    MemoryCategory::Core,
                    None,
                    Some("team"),
                    Some(0.9),
                    Some(&alpha),
                )
                .await
                .unwrap();
            memory
                .store_with_agent(
                    "shared_key",
                    "beta value",
                    MemoryCategory::Core,
                    None,
                    None,
                    None,
                    Some(&beta),
                )
                .await
                .unwrap();
            let alpha_entry = memory
                .get_for_agent("shared_key", &alpha)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(alpha_entry.content, "alpha value");
            assert_eq!(alpha_entry.namespace, "team");
            assert_eq!(alpha_entry.importance, Some(0.9));
            let beta_entry = memory
                .get_for_agent("shared_key", &beta)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(beta_entry.content, "beta value");
            assert_eq!(beta_entry.namespace, "default");
            assert_eq!(beta_entry.importance, None);
            let scoped = memory
                .recall_for_agents(&[&alpha], "shared", 5, None, None, None)
                .await
                .unwrap();
            assert_eq!(scoped.len(), 1);
            assert_eq!(scoped[0].content, "alpha value");
            assert!(memory.forget_for_agent("shared_key", &alpha).await.unwrap());
            assert!(
                memory
                    .get_for_agent("shared_key", &beta)
                    .await
                    .unwrap()
                    .is_some(),
                "deleting alpha's row must not touch beta's row"
            );

            // Session and namespace purges stay inside their scope.
            memory
                .store_with_agent(
                    "alpha_session",
                    "a",
                    MemoryCategory::Core,
                    Some("s1"),
                    None,
                    None,
                    Some(&alpha),
                )
                .await
                .unwrap();
            memory
                .store_with_agent(
                    "beta_session",
                    "b",
                    MemoryCategory::Core,
                    Some("s1"),
                    None,
                    None,
                    Some(&beta),
                )
                .await
                .unwrap();
            assert_eq!(
                memory.purge_session_for_agent("s1", &alpha).await.unwrap(),
                1
            );
            assert!(
                memory
                    .get_for_agent("alpha_session", &alpha)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                memory
                    .get_for_agent("beta_session", &beta)
                    .await
                    .unwrap()
                    .is_some()
            );
            memory
                .store_with_agent(
                    "team_row",
                    "t",
                    MemoryCategory::Core,
                    None,
                    Some("team"),
                    None,
                    Some(&alpha),
                )
                .await
                .unwrap();
            assert_eq!(memory.purge_namespace("team").await.unwrap(), 1);
            assert!(
                memory
                    .get_for_agent("team_row", &alpha)
                    .await
                    .unwrap()
                    .is_none()
            );

            // Export, rename, and purge follow the agent identity, not the alias.
            assert!(
                memory
                    .export_agent("beta")
                    .await
                    .unwrap()
                    .iter()
                    .any(|entry| entry.key == "shared_key")
            );
            assert_eq!(memory.rename_agent("beta", "gamma").await.unwrap(), 1);
            assert_eq!(memory.count_agent("beta").await.unwrap(), 0);
            assert_eq!(memory.count_agent("gamma").await.unwrap(), 1);
            assert!(
                memory
                    .export_agent("gamma")
                    .await
                    .unwrap()
                    .iter()
                    .any(|entry| entry.key == "shared_key")
            );
            assert_eq!(memory.purge_session("s1").await.unwrap(), 1);
            assert_eq!(memory.purge_agent("gamma").await.unwrap(), 1);
            assert!(
                memory
                    .get_for_agent("shared_key", &beta)
                    .await
                    .unwrap()
                    .is_none()
            );

            // Unscoped forget removes the key for every agent.
            memory
                .store_with_agent(
                    "dup_key",
                    "alpha dup",
                    MemoryCategory::Core,
                    None,
                    None,
                    None,
                    Some(&alpha),
                )
                .await
                .unwrap();
            memory
                .store_with_agent(
                    "dup_key",
                    "beta dup",
                    MemoryCategory::Core,
                    None,
                    None,
                    None,
                    Some(&beta),
                )
                .await
                .unwrap();
            assert!(memory.forget("dup_key").await.unwrap());
            assert!(
                memory
                    .get_for_agent("dup_key", &alpha)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                memory
                    .get_for_agent("dup_key", &beta)
                    .await
                    .unwrap()
                    .is_none()
            );

            assert!(memory.forget("ci_key").await.unwrap());
            assert!(memory.get("ci_key").await.unwrap().is_none());
        });

        drop(runtime);

        // Best-effort cleanup; a failure here does not invalidate the test.
        if let Ok(opts) = Opts::from_url(&db_url) {
            let builder = OptsBuilder::from_opts(opts);
            let pool = match Pool::new(builder) {
                Ok(pool) => pool,
                Err(_) => return,
            };
            if let Ok(mut conn) = pool.get_conn() {
                let _ = conn.query_drop(format!("DROP DATABASE IF EXISTS `{schema}`"));
            }
        }
    }
}
