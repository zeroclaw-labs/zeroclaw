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
//! The shared backend is compiled by either the `memory-mariadb` or
//! `memory-mysql` feature; both use the same parameterized SQL against their
//! respective `[storage.mariadb.<alias>]` / `[storage.mysql.<alias>]` entry.

use super::traits::{Memory, MemoryCategory, MemoryEntry, normalize_recent_recall_query};
use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, Utc};
use mysql::prelude::Queryable;
use mysql::{Opts, OptsBuilder, Params, Pool, SslOpts, TxOpts, Value, params};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use uuid::Uuid;

/// Maximum allowed connect timeout (seconds) to avoid unreasonable waits.
const MARIADB_CONNECT_TIMEOUT_CAP_SECS: u64 = 300;

/// Minimum supported server versions. MariaDB 11.4.5+ and MySQL 8.0.17+ are
/// accepted; MySQL 8.4 LTS is the primary MySQL target.
const MIN_MARIADB_VERSION: (u32, u32, u32) = (11, 4, 5);
const MIN_MYSQL_VERSION: (u32, u32, u32) = (8, 0, 17);

/// Which SQL server flavor the configured backend represents. Used only for
/// user-facing messages and attribution; the dialect and schema are shared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlFlavor {
    MariaDb,
    MySql,
}

impl SqlFlavor {
    fn label(self) -> &'static str {
        match self {
            Self::MariaDb => "MariaDB",
            Self::MySql => "MySQL",
        }
    }

    fn backend_name(self) -> &'static str {
        match self {
            Self::MariaDb => "mariadb",
            Self::MySql => "mysql",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerFlavor {
    MariaDb,
    MySql,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ServerVersion {
    flavor: ServerFlavor,
    major: u32,
    minor: u32,
    patch: u32,
}

impl ServerVersion {
    fn tuple(self) -> (u32, u32, u32) {
        (self.major, self.minor, self.patch)
    }
}

/// Shared identity table holding agent aliases and their generated UUIDs.
const AGENTS_TABLE: &str = "agents";

/// Columns a fresh MariaDB memory table must have. An existing table missing
/// any of them predates the agent/namespace schema and is rejected instead of
/// altered in place.
const MEMORY_SCHEMA_COLUMNS: &[&str] = &[
    "id",
    "key",
    "content",
    "category",
    "created_at",
    "updated_at",
    "session_id",
    "agent_id",
    "namespace",
    "importance",
    "superseded_by",
    "pinned",
    "tenant_id",
    "kind",
    "principal_id",
];

/// Columns whose equality must be case-sensitive. They are created with
/// `utf8mb4_0900_bin`, and an existing table that still uses the old collation is
/// rejected rather than served with case-insensitive comparisons.
const BINARY_COLLATION_COLUMNS: &[&str] = &[
    "key",
    "category",
    "session_id",
    "agent_id",
    "namespace",
    "tenant_id",
    "principal_id",
];

/// Timestamp columns that must be `DATETIME`, not the legacy text form.
const TIMESTAMP_COLUMNS: &[&str] = &["created_at", "updated_at"];

fn parse_server_version(raw: &str) -> Option<ServerVersion> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    let flavor = if lower.contains("mariadb") {
        ServerFlavor::MariaDb
    } else {
        ServerFlavor::MySql
    };
    // MariaDB can prepend a replication-compatibility prefix (`5.5.5-10.x`).
    let version = if flavor == ServerFlavor::MariaDb {
        trimmed.strip_prefix("5.5.5-").unwrap_or(trimmed)
    } else {
        trimmed
    };
    let (start, _) = version.char_indices().find(|(_, ch)| ch.is_ascii_digit())?;
    let version = version.get(start..)?;
    let mut parts = version.split(|ch: char| !ch.is_ascii_digit());
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts
        .next()
        .filter(|part| !part.is_empty())?
        .parse::<u32>()
        .ok()?;
    let patch = parts
        .next()
        .filter(|part| !part.is_empty())
        .and_then(|part| part.parse::<u32>().ok())
        .unwrap_or(0);
    Some(ServerVersion {
        flavor,
        major,
        minor,
        patch,
    })
}

fn validate_server_version(raw: &str) -> Result<ServerVersion> {
    let parsed = parse_server_version(raw)
        .with_context(|| format!("unable to determine database server version from `{raw}`"))?;
    match parsed.flavor {
        ServerFlavor::MariaDb if parsed.tuple() < MIN_MARIADB_VERSION => {
            anyhow::bail!(
                "unsupported MariaDB server version `{raw}`: MariaDB {}.{}.{}+ is required",
                MIN_MARIADB_VERSION.0,
                MIN_MARIADB_VERSION.1,
                MIN_MARIADB_VERSION.2
            );
        }
        ServerFlavor::MySql if parsed.tuple() < MIN_MYSQL_VERSION => {
            anyhow::bail!(
                "unsupported MySQL server version `{raw}`: MySQL {}.{}.{}+ is required \
                 (MySQL 8.4 LTS is supported; MySQL 5.7 and older 8.0 releases are not)",
                MIN_MYSQL_VERSION.0,
                MIN_MYSQL_VERSION.1,
                MIN_MYSQL_VERSION.2
            );
        }
        _ => Ok(parsed),
    }
}

fn url_query_value<'a>(url: &'a str, key: &str) -> Option<&'a str> {
    let query = url.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        name.eq_ignore_ascii_case(key).then_some(value)
    })
}

/// Reject connection options that would let `tls = true` fall back to a
/// local socket or explicitly disable TLS. The MySQL driver rejects unknown
/// `sslmode` keys before it can report the conflict, so the URL is checked
/// first.
fn reject_tls_url_options(db_url: &str) -> Result<()> {
    if url_query_value(db_url, "socket").is_some() {
        anyhow::bail!("tls = true requires a TCP connection; remove the socket option from db_url");
    }
    if url_query_value(db_url, "prefer_socket")
        .is_some_and(|value| value.eq_ignore_ascii_case("true") || value == "1")
    {
        anyhow::bail!("tls = true conflicts with prefer_socket=true; remove it from db_url");
    }
    for key in ["sslmode", "ssl-mode"] {
        if url_query_value(db_url, key).is_some_and(|value| value.eq_ignore_ascii_case("disabled"))
        {
            anyhow::bail!("tls = true conflicts with {key}=DISABLED");
        }
    }
    Ok(())
}

fn reject_tls_parsed_options(opts: &Opts) -> Result<()> {
    if opts.get_socket().is_some() {
        anyhow::bail!("tls = true requires a TCP connection; remove the socket option from db_url");
    }
    Ok(())
}

fn parse_timestamp_bound(value: &str, field: &str) -> Result<NaiveDateTime> {
    DateTime::parse_from_rfc3339(value)
        .map(|parsed| parsed.with_timezone(&Utc).naive_utc())
        .with_context(|| format!("invalid `{field}` timestamp `{value}`; expected RFC 3339"))
}

/// Escape LIKE metacharacters so a query is matched literally. The pattern is
/// bound as a parameter and the SQL supplies `ESCAPE '!'`.
fn escape_like(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '!' | '%' | '_') {
            escaped.push('!');
        }
        escaped.push(ch);
    }
    escaped
}

fn check_binary_column_collations(
    collations: &HashMap<String, Option<String>>,
    columns: &[&str],
    qualified_table: &str,
    label: &str,
) -> Result<()> {
    for column in columns {
        let collation = collations.get(*column).and_then(Option::as_deref);
        if !collation.is_some_and(|value| value.eq_ignore_ascii_case("utf8mb4_0900_bin")) {
            let found = collation.unwrap_or("none");
            return Err(incompatible_schema_error(
                qualified_table,
                label,
                &format!("column `{column}` must use utf8mb4_0900_bin, found {found}"),
            ));
        }
    }
    Ok(())
}

fn check_datetime_columns(
    data_types: &HashMap<String, String>,
    columns: &[&str],
    qualified_table: &str,
    label: &str,
) -> Result<()> {
    for column in columns {
        let data_type = data_types.get(*column).map(String::as_str).unwrap_or("");
        if !data_type.eq_ignore_ascii_case("datetime") {
            return Err(incompatible_schema_error(
                qualified_table,
                label,
                &format!("column `{column}` must be DATETIME, found {data_type}"),
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UniqueIndex {
    name: String,
    columns: Vec<String>,
    full_columns: bool,
}

fn columns_are(index: &UniqueIndex, expected: &[&str]) -> bool {
    let mut columns = index.columns.iter();
    expected.iter().all(|want| {
        columns
            .next()
            .is_some_and(|have| have.eq_ignore_ascii_case(want))
    }) && columns.next().is_none()
}

fn check_memory_schema(
    existing: &HashSet<String>,
    unique_indexes: &[UniqueIndex],
    qualified_table: &str,
    label: &str,
) -> Result<()> {
    let missing: Vec<&str> = MEMORY_SCHEMA_COLUMNS
        .iter()
        .copied()
        .filter(|column| !existing.contains(*column))
        .collect();
    if !missing.is_empty() {
        return Err(incompatible_schema_error(
            qualified_table,
            label,
            &format!("missing columns: {}", missing.join(", ")),
        ));
    }
    let has_primary = unique_indexes
        .iter()
        .any(|index| index.name == "primary" && index.full_columns && columns_are(index, &["id"]));
    if !has_primary {
        return Err(incompatible_schema_error(
            qualified_table,
            label,
            "the primary key on `id` is missing or uses prefix columns",
        ));
    }

    let required = ["agent_id", "key"];
    let has_required = unique_indexes
        .iter()
        .any(|index| index.full_columns && columns_are(index, &required));
    if !has_required {
        if unique_indexes
            .iter()
            .any(|index| columns_are(index, &required))
        {
            return Err(incompatible_schema_error(
                qualified_table,
                label,
                "the unique index on (agent_id, `key`) must use full columns",
            ));
        }
        if unique_indexes
            .iter()
            .any(|index| columns_are(index, &["key"]))
        {
            return Err(incompatible_schema_error(
                qualified_table,
                label,
                "the old unique index on `key` is still present",
            ));
        }
        return Err(incompatible_schema_error(
            qualified_table,
            label,
            "the unique index on (agent_id, `key`) is missing",
        ));
    }

    if let Some(extra) = unique_indexes.iter().find(|index| {
        let primary = index.name == "primary" && index.full_columns && columns_are(index, &["id"]);
        let required = index.full_columns && columns_are(index, &required);
        !(primary || required)
    }) {
        if columns_are(extra, &["key"]) {
            return Err(incompatible_schema_error(
                qualified_table,
                label,
                "the old unique index on `key` is still present",
            ));
        }
        return Err(incompatible_schema_error(
            qualified_table,
            label,
            &format!(
                "unexpected unique index `{}` on ({})",
                extra.name,
                extra.columns.join(", ")
            ),
        ));
    }

    Ok(())
}

fn check_agents_schema(
    unique_indexes: &[UniqueIndex],
    qualified_agents: &str,
    label: &str,
) -> Result<()> {
    let has_primary = unique_indexes
        .iter()
        .any(|index| index.name == "primary" && index.full_columns && columns_are(index, &["id"]));
    if !has_primary {
        return Err(incompatible_schema_error(
            qualified_agents,
            label,
            "the primary key on `id` is missing or uses prefix columns",
        ));
    }

    let has_alias = unique_indexes
        .iter()
        .any(|index| index.full_columns && columns_are(index, &["alias"]));
    if !has_alias {
        if unique_indexes
            .iter()
            .any(|index| columns_are(index, &["alias"]))
        {
            return Err(incompatible_schema_error(
                qualified_agents,
                label,
                "the unique index on `alias` must use full columns",
            ));
        }
        return Err(incompatible_schema_error(
            qualified_agents,
            label,
            "the unique index on `alias` is missing",
        ));
    }

    if let Some(extra) = unique_indexes.iter().find(|index| {
        let primary = index.name == "primary" && index.full_columns && columns_are(index, &["id"]);
        let alias = index.full_columns && columns_are(index, &["alias"]);
        !(primary || alias)
    }) {
        return Err(incompatible_schema_error(
            qualified_agents,
            label,
            &format!(
                "unexpected unique index `{}` on ({})",
                extra.name,
                extra.columns.join(", ")
            ),
        ));
    }

    Ok(())
}

fn incompatible_schema_error(qualified_table: &str, label: &str, detail: &str) -> anyhow::Error {
    anyhow::Error::msg(format!(
        "legacy or incompatible {label} memory table {qualified_table}: {detail}. \
         Automatic upgrades are disabled; create a new table or storage alias, \
         or migrate the existing rows manually"
    ))
}

/// MariaDB/MySQL-backed persistent memory.
///
/// CRUD is parameterized; identifiers (database/table) are validated and
/// quoted because they cannot be bound as values.
pub struct MariadbMemory {
    alias: String,
    flavor: SqlFlavor,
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
        Self::new_with_flavor(
            alias,
            db_url,
            schema,
            table,
            connect_timeout_secs,
            tls,
            SqlFlavor::MariaDb,
        )
    }

    pub fn new_with_flavor(
        alias: &str,
        db_url: &str,
        schema: &str,
        table: &str,
        connect_timeout_secs: Option<u64>,
        tls: bool,
        flavor: SqlFlavor,
    ) -> Result<Self> {
        let label = flavor.label();
        validate_identifier(table, "storage table")?;
        if table.eq_ignore_ascii_case(AGENTS_TABLE) {
            anyhow::bail!(
                "storage table name `{table}` is reserved for {label} agent identities; \
                 choose another table name"
            );
        }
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
            Some(schema_name) => format!("{schema_name}.{}", quote_identifier(AGENTS_TABLE)),
            None => quote_identifier(AGENTS_TABLE),
        };

        let pool = Self::initialize_pool(
            db_url,
            connect_timeout_secs,
            tls,
            schema.as_deref(),
            table,
            &qualified_table,
            &qualified_agents,
            flavor,
        )?;

        Ok(Self {
            alias: alias.to_string(),
            flavor,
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
        table: &str,
        qualified_table: &str,
        qualified_agents: &str,
        flavor: SqlFlavor,
    ) -> Result<Pool> {
        let label = flavor.label();
        let db_url = db_url.to_string();
        let schema = schema.map(str::to_string);
        let table = table.to_string();
        let qualified_table = qualified_table.to_string();
        let qualified_agents = qualified_agents.to_string();

        // Pool construction and schema bootstrap are blocking. Run them on a
        // plain OS thread so constructing the backend from inside a Tokio
        // runtime cannot block a worker or deadlock on the runtime.
        let init_handle = std::thread::Builder::new()
            .name("sql-memory-init".to_string())
            .spawn(move || -> Result<Pool> {
                if tls {
                    reject_tls_url_options(&db_url)?;
                }
                let opts = Opts::from_url(&db_url)
                    .with_context(|| format!("invalid {label} connection URL"))?;
                if tls {
                    reject_tls_parsed_options(&opts)?;
                }
                let mut builder = OptsBuilder::from_opts(opts);

                if let Some(timeout_secs) = connect_timeout_secs {
                    let bounded = timeout_secs.min(MARIADB_CONNECT_TIMEOUT_CAP_SECS);
                    builder = builder.tcp_connect_timeout(Some(Duration::from_secs(bounded)));
                }

                if tls {
                    builder = builder
                        .prefer_socket(false)
                        .ssl_opts(Some(SslOpts::default()));
                }

                let pool =
                    Pool::new(builder).with_context(|| format!("failed to create {label} pool"))?;
                let mut conn = pool
                    .get_conn()
                    .with_context(|| format!("failed to connect to {label} memory backend"))?;
                let server_version: Option<String> = conn
                    .query_first("SELECT VERSION()")
                    .with_context(|| format!("failed to query {label} server version"))?;
                let server_version = server_version
                    .with_context(|| format!("{label} server returned no version string"))?;
                validate_server_version(&server_version)?;
                Self::init_schema(
                    &mut conn,
                    schema.as_deref(),
                    &table,
                    &qualified_table,
                    &qualified_agents,
                    label,
                )?;
                drop(conn);
                Ok(pool)
            })
            .with_context(|| format!("failed to spawn {label} initializer thread"))?;

        init_handle.join().map_err(|_| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                "SQL memory initializer thread panicked"
            );
            anyhow::Error::msg("SQL memory initializer thread panicked")
        })?
    }

    fn init_schema(
        conn: &mut mysql::PooledConn,
        schema: Option<&str>,
        table: &str,
        qualified_table: &str,
        qualified_agents: &str,
        label: &str,
    ) -> Result<()> {
        if let Some(schema_name) = schema {
            let create_schema = format!(
                "CREATE DATABASE IF NOT EXISTS {}",
                quote_identifier(schema_name)
            );
            conn.query_drop(create_schema)?;
        }

        let table_existed = Self::table_exists(conn, schema, table)?;
        if table_existed {
            Self::validate_existing_memory_schema(conn, schema, table, qualified_table, label)?;
        }
        if Self::table_exists(conn, schema, AGENTS_TABLE)? {
            Self::validate_existing_agents_schema(conn, schema, qualified_agents, label)?;
        }

        conn.query_drop(format!(
            "
            CREATE TABLE IF NOT EXISTS {qualified_agents} (
                id VARCHAR(64) COLLATE utf8mb4_0900_bin NOT NULL PRIMARY KEY,
                alias VARCHAR(255) COLLATE utf8mb4_0900_bin NOT NULL,
                created_at DATETIME(6) NOT NULL,
                UNIQUE KEY uq_agents_alias (alias)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci
            "
        ))?;

        if !table_existed {
            conn.query_drop(format!(
                "
                CREATE TABLE IF NOT EXISTS {qualified_table} (
                    id VARCHAR(64) NOT NULL PRIMARY KEY,
                    `key` VARCHAR(255) COLLATE utf8mb4_0900_bin NOT NULL,
                    content LONGTEXT NOT NULL,
                    category VARCHAR(64) COLLATE utf8mb4_0900_bin NOT NULL,
                    created_at DATETIME(6) NOT NULL,
                    updated_at DATETIME(6) NOT NULL,
                    session_id VARCHAR(255) COLLATE utf8mb4_0900_bin NULL,
                    agent_id VARCHAR(64) COLLATE utf8mb4_0900_bin NULL,
                    namespace VARCHAR(255) COLLATE utf8mb4_0900_bin NOT NULL DEFAULT 'default',
                    importance DOUBLE NULL,
                    superseded_by VARCHAR(64) NULL,
                    pinned TINYINT(1) NOT NULL DEFAULT 0,
                    tenant_id VARCHAR(255) COLLATE utf8mb4_0900_bin NULL,
                    kind VARCHAR(32) NULL,
                    principal_id VARCHAR(255) COLLATE utf8mb4_0900_bin NULL,
                    UNIQUE KEY uq_memories_agent_key (agent_id, `key`),
                    KEY idx_memories_key (`key`),
                    KEY idx_memories_category (category),
                    KEY idx_memories_session_id (session_id),
                    KEY idx_memories_created_at (created_at),
                    KEY idx_memories_updated_at (updated_at),
                    KEY idx_memories_namespace (namespace)
                ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci
                "
            ))?;
        }

        let now = Utc::now().naive_utc();
        conn.exec_drop(
            format!(
                "INSERT INTO {qualified_agents} (id, alias, created_at) \
                 VALUES (:id, :alias, :created_at) \
                 ON DUPLICATE KEY UPDATE alias = :alias"
            ),
            params! {
                "id" => Uuid::new_v4().to_string(),
                "alias" => "default",
                "created_at" => now,
            },
        )?;

        Ok(())
    }

    fn unique_indexes(
        conn: &mut mysql::PooledConn,
        schema: Option<&str>,
        table: &str,
    ) -> Result<Vec<UniqueIndex>> {
        let rows: Vec<(String, String, Option<u64>)> = conn.exec(
            "SELECT index_name, column_name, sub_part FROM information_schema.statistics \
             WHERE table_schema = COALESCE(?, DATABASE()) AND table_name = ? \
               AND non_unique = 0 \
             ORDER BY index_name, seq_in_index",
            (schema, table),
        )?;
        let mut indexes: HashMap<String, (Vec<String>, bool)> = HashMap::new();
        for (index, column, sub_part) in rows {
            let entry = indexes
                .entry(index.to_ascii_lowercase())
                .or_insert_with(|| (Vec::new(), true));
            entry.0.push(column.to_ascii_lowercase());
            if sub_part.is_some() {
                entry.1 = false;
            }
        }
        Ok(indexes
            .into_iter()
            .map(|(name, (columns, full_columns))| UniqueIndex {
                name,
                columns,
                full_columns,
            })
            .collect())
    }

    fn table_exists(
        conn: &mut mysql::PooledConn,
        schema: Option<&str>,
        table: &str,
    ) -> Result<bool> {
        let rows: Vec<u64> = conn.exec(
            "SELECT COUNT(*) FROM information_schema.tables \
             WHERE table_schema = COALESCE(?, DATABASE()) AND table_name = ?",
            (schema, table),
        )?;
        Ok(rows.first().copied().unwrap_or(0) > 0)
    }

    fn validate_existing_memory_schema(
        conn: &mut mysql::PooledConn,
        schema: Option<&str>,
        table: &str,
        qualified_table: &str,
        label: &str,
    ) -> Result<()> {
        let columns: Vec<(String, Option<String>, String)> = conn.exec(
            "SELECT column_name, collation_name, data_type \
             FROM information_schema.columns \
             WHERE table_schema = COALESCE(?, DATABASE()) AND table_name = ?",
            (schema, table),
        )?;
        let existing: HashSet<String> = columns
            .iter()
            .map(|(name, _, _)| name.to_ascii_lowercase())
            .collect();
        let collations: HashMap<String, Option<String>> = columns
            .iter()
            .map(|(name, collation, _)| (name.to_ascii_lowercase(), collation.clone()))
            .collect();
        let data_types: HashMap<String, String> = columns
            .into_iter()
            .map(|(name, _, data_type)| (name.to_ascii_lowercase(), data_type))
            .collect();

        let unique = Self::unique_indexes(conn, schema, table)?;
        check_memory_schema(&existing, &unique, qualified_table, label)?;
        check_binary_column_collations(
            &collations,
            BINARY_COLLATION_COLUMNS,
            qualified_table,
            label,
        )?;
        check_datetime_columns(&data_types, TIMESTAMP_COLUMNS, qualified_table, label)
    }

    fn validate_existing_agents_schema(
        conn: &mut mysql::PooledConn,
        schema: Option<&str>,
        qualified_agents: &str,
        label: &str,
    ) -> Result<()> {
        let columns: Vec<(String, Option<String>, String)> = conn.exec(
            "SELECT column_name, collation_name, data_type \
             FROM information_schema.columns \
             WHERE table_schema = COALESCE(?, DATABASE()) AND table_name = ?",
            (schema, AGENTS_TABLE),
        )?;
        let existing: HashSet<String> = columns
            .iter()
            .map(|(name, _, _)| name.to_ascii_lowercase())
            .collect();
        for required in ["id", "alias", "created_at"] {
            if !existing.contains(required) {
                return Err(incompatible_schema_error(
                    qualified_agents,
                    label,
                    &format!("missing column: {required}"),
                ));
            }
        }
        let collations: HashMap<String, Option<String>> = columns
            .iter()
            .map(|(name, collation, _)| (name.to_ascii_lowercase(), collation.clone()))
            .collect();
        let data_types: HashMap<String, String> = columns
            .into_iter()
            .map(|(name, _, data_type)| (name.to_ascii_lowercase(), data_type))
            .collect();
        check_binary_column_collations(&collations, &["id", "alias"], qualified_agents, label)?;
        check_datetime_columns(&data_types, &["created_at"], qualified_agents, label)?;
        let unique = Self::unique_indexes(conn, schema, AGENTS_TABLE)?;
        check_agents_schema(&unique, qualified_agents, label)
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
        let created_at: NaiveDateTime = row
            .get::<Option<NaiveDateTime>, _>(4)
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
            timestamp: created_at.and_utc().to_rfc3339(),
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
        prompt_only: bool,
    ) -> Result<Vec<MemoryEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let pool = self.pool.clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let query = normalize_recent_recall_query(query).trim().to_string();
        let pattern = format!("%{}%", escape_like(&query.to_lowercase()));
        let session_id = session_id.map(str::to_string);
        let since = since
            .map(|value| parse_timestamp_bound(value, "since"))
            .transpose()?;
        let until = until
            .map(|value| parse_timestamp_bound(value, "until"))
            .transpose()?;
        let allowed: Vec<String> = allowed_agent_ids
            .map(|ids| ids.iter().map(|id| (*id).to_string()).collect())
            .unwrap_or_default();

        tokio::task::spawn_blocking(move || -> Result<Vec<MemoryEntry>> {
            let mut conn = pool.get_conn()?;
            let like_escape = "ESCAPE '!'";
            // Recent/time-only recall rows stay unscored so rerank and the
            // min_relevance_score filter keep them instead of dropping 0.0.
            let score_expr = format!(
                "CAST(
                  CASE WHEN :query = '' THEN NULL ELSE
                    CASE
                      WHEN LOWER(m.`key`) LIKE :pattern {like_escape}
                       AND LOWER(m.content) LIKE :pattern {like_escape} THEN 1.0
                      WHEN LOWER(m.`key`) LIKE :pattern {like_escape} THEN 0.75
                      WHEN LOWER(m.content) LIKE :pattern {like_escape} THEN 0.5
                      ELSE 0.0
                    END
                  END
                AS DOUBLE)"
            );
            let mut sql = format!(
                "SELECT {} FROM {qualified_table} m \
                 LEFT JOIN {qualified_agents} a ON a.id = m.agent_id \
                 WHERE (:query = '' OR \
                        LOWER(m.`key`) LIKE :pattern {like_escape} OR \
                        LOWER(m.content) LIKE :pattern {like_escape})",
                Self::select_columns(&score_expr)
            );
            let mut values: HashMap<Vec<u8>, Value> = HashMap::new();
            values.insert(b"query".to_vec(), Value::from(query));
            values.insert(b"pattern".to_vec(), Value::from(pattern));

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
            // Prompt recall drops raw user autosaves before ORDER BY/LIMIT so
            // they cannot take every slot; archival recall keeps them.
            if prompt_only {
                sql.push_str(PROMPT_KEY_FILTER);
                values.insert(
                    b"autosave_key".to_vec(),
                    Value::from(autosave_key_pattern()),
                );
            }

            #[expect(
                clippy::cast_possible_wrap,
                reason = "MySQL LIMIT is bound as a signed 64-bit integer"
            )]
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

/// Prompt-only predicate; binds `autosave_key` to [`autosave_key_pattern`].
const PROMPT_KEY_FILTER: &str = " AND m.`key` NOT REGEXP :autosave_key";

/// Unicode `White_Space`, the set Rust's `str::trim` strips.
const TRIM_WHITESPACE: &[u32] = &[
    0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x20, 0x85, 0xA0, 0x1680, 0x2000, 0x2001, 0x2002, 0x2003, 0x2004,
    0x2005, 0x2006, 0x2007, 0x2008, 0x2009, 0x200A, 0x2028, 0x2029, 0x202F, 0x205F, 0x3000,
];

/// Regex matching keys that `is_user_autosave_key` treats as raw user
/// autosaves, so the predicate runs before SQL LIMIT. `TRIM` strips only one
/// string, so surrounding whitespace is matched explicitly. Case folding is
/// ASCII-only via explicit classes, and `(?-i)` keeps a case-insensitive
/// collation from widening `[Ss]` to non-ASCII folds. `\x{..}` escapes are
/// understood by both MariaDB (PCRE2) and MySQL (ICU); the pattern is bound,
/// never spliced into SQL, so `NO_BACKSLASH_ESCAPES` does not matter.
fn autosave_key_pattern() -> String {
    let ws: String = TRIM_WHITESPACE
        .iter()
        .map(|code| format!("\\x{{{code:x}}}"))
        .collect();
    format!("(?-i)^[{ws}]*[Uu][Ss][Ee][Rr]_[Mm][Ss][Gg](_|[{ws}]*$)")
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
        self.flavor.backend_name()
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

    async fn recall(
        &self,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        self.recall_inner(None, query, limit, session_id, since, until, false)
            .await
    }

    async fn recall_for_prompt(
        &self,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        self.recall_inner(None, query, limit, session_id, None, None, true)
            .await
    }

    async fn recall_for_prompt_for_agents(
        &self,
        allowed_agent_ids: &[&str],
        query: &str,
        limit: usize,
        session_id: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        // Same empty-allowlist meaning as `recall_for_agents`.
        let allowed = (!allowed_agent_ids.is_empty()).then_some(allowed_agent_ids);
        self.recall_inner(allowed, query, limit, session_id, None, None, true)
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
        let qualified_agents = self.qualified_agents.clone();
        let from = from.to_string();
        let to = to.to_string();

        tokio::task::spawn_blocking(move || -> Result<usize> {
            let mut conn = pool.get_conn()?;
            let mut tx = conn.start_transaction(TxOpts::default())?;
            let existing_alias: Option<String> = tx.exec_first(
                format!("SELECT id FROM {qualified_agents} WHERE alias = :to LIMIT 1"),
                params! { "to" => to.clone() },
            )?;
            if existing_alias.is_some() {
                anyhow::bail!(
                    "cannot rename agent memory to `{to}`: that alias already exists; refusing to \
                     replace its identity"
                );
            }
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
        let namespace = namespace.unwrap_or("default").to_string();
        let agent_id = agent_id.map(str::to_string);

        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut conn = pool.get_conn()?;
            let now = Utc::now().naive_utc();
            let agent_id = match agent_id {
                Some(agent_id) => agent_id,
                None => conn
                    .query_first::<String, _>(format!(
                        "SELECT id FROM {qualified_agents} WHERE alias = 'default' LIMIT 1"
                    ))?
                    .context("default agent row is missing; unscoped memory cannot be stored")?,
            };
            let sql = format!(
                "INSERT INTO {qualified_table} \
                    (id, `key`, content, category, created_at, updated_at, session_id, \
                     agent_id, namespace, importance) \
                 VALUES \
                    (:id, :key, :content, :category, :created_at, :updated_at, :session_id, \
                     :agent_id, :namespace, :importance) \
                 ON DUPLICATE KEY UPDATE \
                    content = :content, \
                    category = :category, \
                    updated_at = :updated_at, \
                    session_id = :session_id, \
                    namespace = :namespace, \
                    importance = :importance"
            );
            conn.exec_drop(
                sql,
                params! {
                    "id" => Uuid::new_v4().to_string(),
                    "key" => key,
                    "content" => content,
                    "category" => category,
                    "created_at" => now,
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
        self.recall_inner(allowed, query, limit, session_id, since, until, false)
            .await
    }

    async fn ensure_agent_uuid(&self, alias: &str) -> Result<String> {
        let pool = self.pool.clone();
        let qualified_agents = self.qualified_agents.clone();
        let alias = alias.to_string();

        tokio::task::spawn_blocking(move || -> Result<String> {
            let mut conn = pool.get_conn()?;
            let now = Utc::now().naive_utc();
            conn.exec_drop(
                format!(
                    "INSERT INTO {qualified_agents} (id, alias, created_at) \
                     VALUES (:id, :alias, :created_at) \
                     ON DUPLICATE KEY UPDATE alias = :alias"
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
    use crate::traits::StoreOptions;
    use chrono::{Duration, FixedOffset, SecondsFormat};

    fn test_db_url() -> String {
        #[cfg(feature = "memory-mysql")]
        if std::env::var_os("ZEROCLAW_TEST_MYSQL_URL").is_some() {
            return std::env::var("ZEROCLAW_TEST_MYSQL_URL").unwrap_or_default();
        }
        let env_name = if cfg!(feature = "memory-mariadb") {
            "ZEROCLAW_TEST_MARIADB_URL"
        } else {
            "ZEROCLAW_TEST_MYSQL_URL"
        };
        std::env::var(env_name)
            .unwrap_or_else(|_| panic!("set {env_name} to run ignored SQL memory tests"))
    }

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
    fn reserved_agents_table_name_is_rejected() {
        for table in ["agents", "AGENTS", "Agents"] {
            let error = MariadbMemory::new(
                "test",
                "mysql://user:password@127.0.0.1:3306/zeroclaw",
                "",
                table,
                Some(1),
                false,
            )
            .err()
            .expect("the agents identity table name must be rejected");
            assert!(
                error.to_string().contains("reserved"),
                "error should explain the reserved name: {error}"
            );
            assert!(
                error.to_string().contains(table),
                "error should name the rejected table: {error}"
            );
        }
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
    fn non_binary_collation_is_rejected() {
        let mut collations = HashMap::new();
        for column in BINARY_COLLATION_COLUMNS {
            collations.insert((*column).to_string(), Some("utf8mb4_0900_bin".to_string()));
        }
        assert!(
            check_binary_column_collations(
                &collations,
                BINARY_COLLATION_COLUMNS,
                "`db`.`memories`",
                "MariaDB",
            )
            .is_ok()
        );

        collations.insert("key".to_string(), Some("utf8mb4_unicode_ci".to_string()));
        let error = check_binary_column_collations(
            &collations,
            BINARY_COLLATION_COLUMNS,
            "`db`.`memories`",
            "MariaDB",
        )
        .expect_err("unicode_ci must be rejected");
        let message = error.to_string();
        assert!(message.contains("`key`"), "{message}");
        assert!(message.contains("utf8mb4_0900_bin"), "{message}");

        collations.insert("key".to_string(), Some("utf8mb4_bin".to_string()));
        let error = check_binary_column_collations(
            &collations,
            BINARY_COLLATION_COLUMNS,
            "`db`.`memories`",
            "MariaDB",
        )
        .expect_err("the PAD SPACE utf8mb4_bin collation must be rejected");
        assert!(error.to_string().contains("utf8mb4_0900_bin"), "{error}");
    }

    #[test]
    fn non_datetime_timestamp_is_rejected() {
        let mut types = HashMap::from([
            ("created_at".to_string(), "datetime".to_string()),
            ("updated_at".to_string(), "datetime".to_string()),
        ]);
        assert!(
            check_datetime_columns(&types, TIMESTAMP_COLUMNS, "`db`.`memories`", "MariaDB").is_ok()
        );

        types.insert("updated_at".to_string(), "varchar".to_string());
        let error = check_datetime_columns(&types, TIMESTAMP_COLUMNS, "`db`.`memories`", "MariaDB")
            .expect_err("VARCHAR timestamps must be rejected");
        let message = error.to_string();
        assert!(message.contains("`updated_at`"), "{message}");
        assert!(message.contains("DATETIME"), "{message}");
    }

    #[test]
    fn parses_mysql_and_mariadb_server_versions() {
        assert_eq!(
            parse_server_version("8.4.3"),
            Some(ServerVersion {
                flavor: ServerFlavor::MySql,
                major: 8,
                minor: 4,
                patch: 3,
            })
        );
        assert!(validate_server_version("8.4.3").is_ok());
        assert!(validate_server_version("8.0.17").is_ok());
        let error = validate_server_version("8.0.16")
            .expect_err("MySQL 8.0.16 is below the supported floor");
        assert!(error.to_string().contains("8.0.17"), "{error}");
        let error = validate_server_version("5.7.44").expect_err("MySQL 5.7 is not supported");
        assert!(error.to_string().contains("unsupported MySQL"), "{error}");

        let mariadb = parse_server_version("11.8.2-MariaDB-ubu2404").unwrap();
        assert_eq!(mariadb.flavor, ServerFlavor::MariaDb);
        assert_eq!(mariadb.tuple(), (11, 8, 2));
        assert!(validate_server_version("11.8.2-MariaDB-ubu2404").is_ok());
        assert!(validate_server_version("5.5.5-11.4.5-MariaDB").is_ok());
        let error = validate_server_version("10.11.6-MariaDB")
            .expect_err("MariaDB below 11.4.5 is rejected");
        assert!(error.to_string().contains("unsupported MariaDB"), "{error}");
    }

    #[test]
    fn parse_timestamp_bound_normalizes_to_utc() {
        let utc = parse_timestamp_bound("2026-01-02T03:04:05.123456Z", "since").unwrap();
        let plus_two = parse_timestamp_bound("2026-01-02T05:04:05.123456+02:00", "since").unwrap();
        assert_eq!(utc, plus_two);
        assert!(parse_timestamp_bound("not-a-date", "since").is_err());
    }

    #[test]
    fn tls_rejects_socket_and_downgrade_options() {
        for url in [
            "mysql://user:secret@db.example:3306/zeroclaw?socket=/tmp/mysql.sock",
            "mysql://user:secret@db.example:3306/zeroclaw?prefer_socket=true",
            "mysql://user:secret@db.example:3306/zeroclaw?sslmode=DISABLED",
            "mysql://user:secret@db.example:3306/zeroclaw?ssl-mode=disabled",
            "mysql://user:secret@db.example:3306/zeroclaw?%73ocket=/tmp/mysql.sock",
        ] {
            let error = MariadbMemory::new("test", url, "", "memories", Some(1), true)
                .err()
                .unwrap_or_else(|| panic!("{url} must be rejected before connecting"));
            assert!(!error.to_string().contains("secret"), "{error}");
        }
    }

    #[test]
    fn tls_rejects_plaintext_endpoint() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                drop(stream);
            }
        });

        let url = format!("mysql://user:secret-marker@127.0.0.1:{port}/zeroclaw");
        let error = MariadbMemory::new("test", &url, "", "memories", Some(2), true)
            .err()
            .expect("TLS against a plaintext endpoint must fail");
        accept.join().unwrap();
        let message = format!("{error:#}");
        assert!(!message.contains("secret-marker"), "{message}");
    }

    #[test]
    fn tls_connection_error_does_not_leak_credentials() {
        let url = "mysql://zeroclaw:secret-marker@127.0.0.1:1/zeroclaw";
        let error = MariadbMemory::new("test", url, "", "memories", Some(1), true)
            .err()
            .expect("unreachable endpoint should fail");
        let message = format!("{error:#}");
        assert!(!message.contains("secret-marker"), "{message}");
        assert!(!message.contains("mysql://"), "{message}");
    }

    #[test]
    fn escape_like_treats_wildcards_literally() {
        assert_eq!(escape_like("100%"), "100!%");
        assert_eq!(escape_like("a_b"), "a!_b");
        assert_eq!(escape_like("bang!"), "bang!!");
        assert_eq!(escape_like(r"a\b"), r"a\b");
        assert_eq!(escape_like("plain"), "plain");
    }

    fn fresh_memory_columns() -> HashSet<String> {
        MEMORY_SCHEMA_COLUMNS
            .iter()
            .map(|column| (*column).to_string())
            .collect()
    }

    fn unique_index(name: &str, columns: &[&str], full_columns: bool) -> UniqueIndex {
        UniqueIndex {
            name: name.to_string(),
            columns: columns.iter().map(|column| (*column).to_string()).collect(),
            full_columns,
        }
    }

    fn fresh_unique_indexes() -> Vec<UniqueIndex> {
        vec![
            unique_index("primary", &["id"], true),
            unique_index("uq_memories_agent_key", &["agent_id", "key"], true),
        ]
    }

    #[test]
    fn fresh_memory_schema_shape_is_accepted() {
        assert!(
            check_memory_schema(
                &fresh_memory_columns(),
                &fresh_unique_indexes(),
                "`db`.`memories`",
                "MariaDB"
            )
            .is_ok()
        );
    }

    #[test]
    fn extra_nullable_memory_columns_are_accepted() {
        let mut columns = fresh_memory_columns();
        columns.insert("operator_note".to_string());
        assert!(
            check_memory_schema(
                &columns,
                &fresh_unique_indexes(),
                "`db`.`memories`",
                "MariaDB"
            )
            .is_ok()
        );
    }

    #[test]
    fn legacy_memory_schema_is_rejected() {
        let mut columns = fresh_memory_columns();
        columns.remove("agent_id");
        let error = check_memory_schema(
            &columns,
            &fresh_unique_indexes(),
            "`db`.`memories`",
            "MariaDB",
        )
        .expect_err("missing agent_id must be rejected");
        let message = error.to_string();
        assert!(message.contains("legacy"), "{message}");
        assert!(message.contains("migrate"), "{message}");
        assert!(!message.contains("mysql://"), "{message}");
    }

    #[test]
    fn old_global_key_index_is_rejected() {
        let mut indexes = fresh_unique_indexes();
        indexes.push(unique_index("key", &["key"], true));
        let error = check_memory_schema(
            &fresh_memory_columns(),
            &indexes,
            "`db`.`memories`",
            "MariaDB",
        )
        .expect_err("the old unique key index must be rejected");
        assert!(error.to_string().contains("old unique index"), "{error}");
    }

    #[test]
    fn conflicting_unique_index_is_rejected() {
        let mut indexes = fresh_unique_indexes();
        indexes.push(unique_index(
            "uq_namespace_key",
            &["namespace", "key"],
            true,
        ));
        let error = check_memory_schema(
            &fresh_memory_columns(),
            &indexes,
            "`db`.`memories`",
            "MariaDB",
        )
        .expect_err("an extra unique index must be rejected");
        assert!(
            error.to_string().contains("unexpected unique index"),
            "{error}"
        );
    }

    #[test]
    fn prefix_composite_index_is_rejected() {
        let indexes = vec![
            unique_index("primary", &["id"], true),
            unique_index("uq_memories_agent_key", &["agent_id", "key"], false),
        ];
        let error = check_memory_schema(
            &fresh_memory_columns(),
            &indexes,
            "`db`.`memories`",
            "MariaDB",
        )
        .expect_err("a prefix composite index must be rejected");
        assert!(error.to_string().contains("full columns"), "{error}");
    }

    #[test]
    fn extra_prefix_composite_index_is_rejected() {
        let mut indexes = fresh_unique_indexes();
        indexes.push(unique_index(
            "uq_memories_agent_key_prefix",
            &["agent_id", "key"],
            false,
        ));
        let error = check_memory_schema(
            &fresh_memory_columns(),
            &indexes,
            "`db`.`memories`",
            "MariaDB",
        )
        .expect_err("an extra prefix unique index must be rejected");
        assert!(
            error
                .to_string()
                .contains("unexpected unique index `uq_memories_agent_key_prefix`"),
            "{error}"
        );
    }

    #[test]
    fn missing_composite_index_is_rejected() {
        let indexes = vec![unique_index("primary", &["id"], true)];
        let error = check_memory_schema(
            &fresh_memory_columns(),
            &indexes,
            "`db`.`memories`",
            "MariaDB",
        )
        .expect_err("the composite unique index must be required");
        assert!(error.to_string().contains("(agent_id"), "{error}");
    }

    #[test]
    fn agents_schema_requires_primary_and_unique_alias() {
        let fresh = vec![
            unique_index("primary", &["id"], true),
            unique_index("uq_agents_alias", &["alias"], true),
        ];
        assert!(check_agents_schema(&fresh, "`db`.`agents`", "MariaDB").is_ok());

        let no_alias = vec![unique_index("primary", &["id"], true)];
        let error = check_agents_schema(&no_alias, "`db`.`agents`", "MariaDB")
            .expect_err("missing unique alias index must be rejected");
        assert!(
            error.to_string().contains("unique index on `alias`"),
            "{error}"
        );

        let prefix_alias = vec![
            unique_index("primary", &["id"], true),
            unique_index("uq_agents_alias", &["alias"], false),
        ];
        let error = check_agents_schema(&prefix_alias, "`db`.`agents`", "MariaDB")
            .expect_err("prefix alias index must be rejected");
        assert!(error.to_string().contains("full columns"), "{error}");

        let mut extra_prefix_alias = fresh.clone();
        extra_prefix_alias.push(unique_index("uq_agents_alias_prefix", &["alias"], false));
        let error = check_agents_schema(&extra_prefix_alias, "`db`.`agents`", "MariaDB")
            .expect_err("extra prefix alias index must be rejected");
        assert!(
            error.to_string().contains("unexpected unique index"),
            "{error}"
        );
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
        let db_url = test_db_url();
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

            let original = memory.get("ci_key").await.unwrap().unwrap();
            memory
                .store_with_metadata(
                    "ci_key",
                    "MariaDB CI value updated",
                    MemoryCategory::Daily,
                    Some("ci_session_2"),
                    Some("team_a"),
                    Some(0.8),
                )
                .await
                .unwrap();
            let updated = memory.get("ci_key").await.unwrap().unwrap();
            assert_eq!(updated.content, "MariaDB CI value updated");
            assert_eq!(updated.category, MemoryCategory::Daily);
            assert_eq!(updated.session_id.as_deref(), Some("ci_session_2"));
            assert_eq!(updated.namespace, "team_a");
            assert_eq!(updated.importance, Some(0.8));
            assert_eq!(updated.timestamp, original.timestamp);
            assert_eq!(memory.count().await.unwrap(), 1);

            let reopened = MariadbMemory::new("ci", &db_url, &schema, "memories", Some(5), false)
                .expect("fresh schema should validate on reopen");
            assert_eq!(reopened.count().await.unwrap(), 1);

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
                assert!(
                    recent.iter().all(|entry| entry.score.is_none()),
                    "query {query:?} must leave recent rows unscored: {:?}",
                    recent.iter().map(|entry| entry.score).collect::<Vec<_>>()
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

            let daily = memory
                .list(Some(&MemoryCategory::Daily), None)
                .await
                .unwrap();
            assert!(daily.iter().any(|entry| entry.key == "ci_key"));
            let session_rows = memory.list(None, Some("ci_session_2")).await.unwrap();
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
            assert!(
                scored.iter().all(|entry| entry
                    .score
                    .is_some_and(|score| (0.0..=1.0).contains(&score))),
                "MariaDB keyword scores must stay in the normalized 0..=1 range"
            );
            assert!(
                scored[0].score.unwrap() > scored[1].score.unwrap(),
                "key matches must outrank content-only matches"
            );
            assert!(
                scored[1].score.unwrap() >= 0.4,
                "content-only matches must clear the default min_relevance_score: {:?}",
                scored[1]
            );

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

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_MARIADB_URL"]
    fn legacy_memory_table_is_rejected_without_changes() {
        let db_url = test_db_url();
        let password = Opts::from_url(&db_url)
            .ok()
            .and_then(|opts| opts.get_pass().map(str::to_owned));
        let schema = format!("zc_mem_legacy_{}", Uuid::new_v4().simple());

        let opts = Opts::from_url(&db_url).expect("test URL should parse");
        let pool = Pool::new(OptsBuilder::from_opts(opts)).expect("create pool");
        let mut conn = pool.get_conn().expect("connect to test MariaDB");

        conn.query_drop(format!("CREATE DATABASE `{schema}`"))
            .expect("create isolated database");
        conn.query_drop(format!(
            "CREATE TABLE `{schema}`.`memories` (
                id VARCHAR(64) NOT NULL PRIMARY KEY,
                `key` VARCHAR(255) NOT NULL,
                content LONGTEXT NOT NULL,
                category VARCHAR(64) NOT NULL,
                created_at VARCHAR(40) NOT NULL,
                updated_at VARCHAR(40) NOT NULL,
                session_id VARCHAR(255) NULL,
                UNIQUE KEY `key` (`key`)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci"
        ))
        .expect("create legacy table");

        let columns_before = information_schema_columns(&mut conn, &schema);
        let indexes_before = information_schema_indexes(&mut conn, &schema);

        let error = MariadbMemory::new("ci", &db_url, &schema, "memories", Some(5), false)
            .err()
            .expect("legacy schema must fail");
        let message = format!("{error:#}");
        assert!(message.contains("legacy"), "{message}");
        assert!(message.contains("migrate"), "{message}");
        assert!(!message.contains(&db_url), "error leaked db_url: {message}");
        if let Some(password) = password.as_deref().filter(|value| !value.is_empty()) {
            assert!(
                !message.contains(password),
                "error leaked password: {message}"
            );
        }

        assert_eq!(
            information_schema_columns(&mut conn, &schema),
            columns_before,
            "legacy columns must not be altered"
        );
        assert_eq!(
            information_schema_indexes(&mut conn, &schema),
            indexes_before,
            "legacy indexes must not be altered"
        );
        let agents: Vec<u64> = conn
            .exec(
                "SELECT COUNT(*) FROM information_schema.tables \
                 WHERE table_schema = :schema AND table_name = 'agents'",
                params! { "schema" => schema.as_str() },
            )
            .expect("count agents tables");
        assert_eq!(
            agents.first().copied().unwrap_or(0),
            0,
            "rejecting a legacy table must not create the agents table"
        );

        let _ = conn.query_drop(format!("DROP DATABASE IF EXISTS `{schema}`"));
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_MARIADB_URL"]
    fn extra_nullable_memory_column_survives_reopen() {
        let db_url = test_db_url();
        let schema = format!("zc_mem_extra_col_{}", Uuid::new_v4().simple());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            let memory = MariadbMemory::new("ci", &db_url, &schema, "memories", Some(5), false)
                .expect("should initialize MariaDB memory backend");
            memory
                .store("extra_col_key", "preserved", MemoryCategory::Core, None)
                .await
                .unwrap();
            let mut conn = memory.pool.get_conn().expect("connect");
            conn.query_drop(format!(
                "ALTER TABLE {} ADD COLUMN operator_note VARCHAR(255) NULL",
                memory.qualified_table
            ))
            .expect("add optional operator column");
            drop(conn);

            let reopened = MariadbMemory::new("ci", &db_url, &schema, "memories", Some(5), false)
                .expect("existing table with an extra nullable column must reopen");
            let entry = reopened
                .get("extra_col_key")
                .await
                .unwrap()
                .expect("existing row should remain readable");
            assert_eq!(entry.content, "preserved");
            reopened
                .store(
                    "after_extra_col",
                    "still writable",
                    MemoryCategory::Core,
                    None,
                )
                .await
                .unwrap();
            assert_eq!(
                reopened
                    .get("after_extra_col")
                    .await
                    .unwrap()
                    .expect("new row should be readable")
                    .content,
                "still writable"
            );
        });

        drop(runtime);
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

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_MARIADB_URL"]
    fn plain_datetime_and_alternate_content_collation_reopen() {
        let db_url = test_db_url();
        let schema = format!("zc_mem_compat_{}", Uuid::new_v4().simple());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            let memory = MariadbMemory::new("ci", &db_url, &schema, "memories", Some(5), false)
                .expect("should initialize MariaDB memory backend");
            memory
                .store("compat_key", "MiXeD case", MemoryCategory::Core, None)
                .await
                .unwrap();
            let mut conn = memory.pool.get_conn().expect("connect");
            conn.query_drop(format!(
                "ALTER TABLE {} \
                 MODIFY COLUMN created_at DATETIME NOT NULL, \
                 MODIFY COLUMN updated_at DATETIME NOT NULL, \
                 MODIFY COLUMN content LONGTEXT CHARACTER SET utf8mb4 \
                 COLLATE utf8mb4_general_ci NOT NULL",
                memory.qualified_table
            ))
            .expect("relax timestamp precision and content collation");
            drop(conn);

            let reopened = MariadbMemory::new("ci", &db_url, &schema, "memories", Some(5), false)
                .expect("plain DATETIME and alternate content collation must reopen");
            let entry = reopened
                .get("compat_key")
                .await
                .unwrap()
                .expect("existing row should remain readable");
            assert_eq!(entry.content, "MiXeD case");
            reopened
                .store("compat_after", "still writable", MemoryCategory::Core, None)
                .await
                .unwrap();
            assert_eq!(
                reopened
                    .get("compat_after")
                    .await
                    .unwrap()
                    .expect("new row should be readable")
                    .content,
                "still writable"
            );
        });

        drop(runtime);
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

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_MARIADB_URL"]
    fn mariadb_exact_equality_and_like_escaping() {
        let db_url = test_db_url();
        let schema = format!("zc_mem_exact_{}", Uuid::new_v4().simple());

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            let memory = MariadbMemory::new("ci", &db_url, &schema, "memories", Some(5), false)
                .expect("should initialize MariaDB memory backend");

            memory
                .store("Key", "upper", MemoryCategory::Core, None)
                .await
                .unwrap();
            memory
                .store("key", "lower", MemoryCategory::Core, None)
                .await
                .unwrap();
            assert_eq!(memory.get("Key").await.unwrap().unwrap().content, "upper");
            assert_eq!(memory.get("key").await.unwrap().unwrap().content, "lower");
            assert_eq!(memory.count().await.unwrap(), 2);
            let recalled = memory.recall("KEY", 10, None, None, None).await.unwrap();
            assert!(recalled.iter().any(|entry| entry.key == "key"));
            assert!(memory.forget("Key").await.unwrap());
            assert!(memory.get("Key").await.unwrap().is_none());
            assert!(memory.get("key").await.unwrap().is_some());

            memory
                .store("trail", "without space", MemoryCategory::Core, None)
                .await
                .unwrap();
            memory
                .store("trail ", "with space", MemoryCategory::Core, None)
                .await
                .unwrap();
            assert_eq!(
                memory.get("trail").await.unwrap().unwrap().content,
                "without space"
            );
            assert_eq!(
                memory.get("trail ").await.unwrap().unwrap().content,
                "with space"
            );

            memory
                .store("session_upper", "S", MemoryCategory::Core, Some("S"))
                .await
                .unwrap();
            memory
                .store("session_lower", "s", MemoryCategory::Core, Some("s"))
                .await
                .unwrap();
            assert_eq!(memory.purge_session("S").await.unwrap(), 1);
            assert!(memory.get("session_upper").await.unwrap().is_none());
            assert!(memory.get("session_lower").await.unwrap().is_some());

            memory
                .store_with_agent(
                    "namespace_upper",
                    "Team",
                    MemoryCategory::Core,
                    None,
                    Some("Team"),
                    None,
                    None,
                )
                .await
                .unwrap();
            memory
                .store_with_agent(
                    "namespace_lower",
                    "team",
                    MemoryCategory::Core,
                    None,
                    Some("team"),
                    None,
                    None,
                )
                .await
                .unwrap();
            assert_eq!(memory.purge_namespace("Team").await.unwrap(), 1);
            assert!(memory.get("namespace_upper").await.unwrap().is_none());
            assert!(memory.get("namespace_lower").await.unwrap().is_some());

            let upper = memory.ensure_agent_uuid("Alpha").await.unwrap();
            let lower = memory.ensure_agent_uuid("alpha").await.unwrap();
            assert_ne!(upper, lower, "agent aliases are case-sensitive");
            let no_space = memory.ensure_agent_uuid("Trail").await.unwrap();
            let space = memory.ensure_agent_uuid("Trail ").await.unwrap();
            assert_ne!(no_space, space, "agent aliases keep trailing spaces");

            memory
                .store("percent_key", "100% done", MemoryCategory::Core, None)
                .await
                .unwrap();
            memory
                .store("underscore_key", "a_b token", MemoryCategory::Core, None)
                .await
                .unwrap();
            memory
                .store("plain_key", "plain text", MemoryCategory::Core, None)
                .await
                .unwrap();
            memory
                .store("axb_key", "axb token", MemoryCategory::Core, None)
                .await
                .unwrap();
            memory
                .store("slash_key", r"back\slash", MemoryCategory::Core, None)
                .await
                .unwrap();
            memory
                .store("bang_key", "wow! token", MemoryCategory::Core, None)
                .await
                .unwrap();

            let percent = memory.recall("100%", 20, None, None, None).await.unwrap();
            assert!(percent.iter().any(|entry| entry.key == "percent_key"));
            assert!(!percent.iter().any(|entry| entry.key == "plain_key"));

            let underscore = memory.recall("a_b", 20, None, None, None).await.unwrap();
            assert!(underscore.iter().any(|entry| entry.key == "underscore_key"));
            assert!(!underscore.iter().any(|entry| entry.key == "axb_key"));

            let wildcard = memory.recall("%", 20, None, None, None).await.unwrap();
            assert!(wildcard.iter().any(|entry| entry.key == "percent_key"));
            assert!(!wildcard.iter().any(|entry| entry.key == "plain_key"));

            let slash = memory.recall(r"\", 20, None, None, None).await.unwrap();
            assert!(slash.iter().any(|entry| entry.key == "slash_key"));

            let bang = memory.recall("!", 20, None, None, None).await.unwrap();
            assert!(bang.iter().any(|entry| entry.key == "bang_key"));
            assert!(!bang.iter().any(|entry| entry.key == "plain_key"));

            memory
                .store_with_metadata(
                    "meta_key",
                    "metadata row",
                    MemoryCategory::Core,
                    None,
                    Some("meta_ns"),
                    Some(0.75),
                )
                .await
                .unwrap();
            let meta = memory.get("meta_key").await.unwrap().unwrap();
            assert_eq!(meta.namespace, "meta_ns");
            assert_eq!(meta.importance, Some(0.75));

            memory
                .store_with_options(
                    "options_key",
                    "options row",
                    MemoryCategory::Core,
                    None,
                    StoreOptions {
                        namespace: Some("options_ns".to_string()),
                        importance: Some(0.4),
                        ..StoreOptions::default()
                    },
                )
                .await
                .unwrap();
            let options = memory.get("options_key").await.unwrap().unwrap();
            assert_eq!(options.namespace, "options_ns");
            assert_eq!(options.importance, Some(0.4));
        });

        drop(runtime);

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

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_MARIADB_URL"]
    fn mariadb_existing_index_validation_rejects_bad_indexes() {
        let db_url = test_db_url();
        let schema = format!("zc_mem_indexes_{}", Uuid::new_v4().simple());

        let memory = MariadbMemory::new("ci", &db_url, &schema, "memories", Some(5), false)
            .expect("should initialize MariaDB schema");
        let table = memory.qualified_table.clone();
        let agents = memory.qualified_agents.clone();
        let mut conn = memory.pool.get_conn().expect("connect");

        conn.query_drop(format!(
            "ALTER TABLE {table} DROP INDEX uq_memories_agent_key, \
             ADD UNIQUE KEY uq_memories_agent_key (agent_id, `key`(100))"
        ))
        .expect("replace composite index with prefix index");
        let error = MariadbMemory::new("ci", &db_url, &schema, "memories", Some(5), false)
            .err()
            .expect("prefix index must be rejected");
        assert!(error.to_string().contains("full columns"), "{error}");

        conn.query_drop(format!(
            "ALTER TABLE {table} DROP INDEX uq_memories_agent_key, \
             ADD UNIQUE KEY uq_memories_agent_key (agent_id, `key`)"
        ))
        .expect("restore full composite index");
        conn.query_drop(format!(
            "ALTER TABLE {table} ADD UNIQUE KEY uq_agent_key_prefix (agent_id, `key`(100))"
        ))
        .expect("add prefix unique index alongside the full index");
        let error = MariadbMemory::new("ci", &db_url, &schema, "memories", Some(5), false)
            .err()
            .expect("extra prefix unique index must be rejected");
        assert!(
            error
                .to_string()
                .contains("unexpected unique index `uq_agent_key_prefix`"),
            "{error}"
        );
        conn.query_drop(format!(
            "ALTER TABLE {table} DROP INDEX uq_agent_key_prefix"
        ))
        .expect("drop prefix unique index");

        conn.query_drop(format!(
            "ALTER TABLE {table} ADD UNIQUE KEY uq_namespace_key (namespace, `key`)"
        ))
        .expect("add conflicting unique index");
        let error = MariadbMemory::new("ci", &db_url, &schema, "memories", Some(5), false)
            .err()
            .expect("extra unique index must be rejected");
        assert!(
            error.to_string().contains("unexpected unique index"),
            "{error}"
        );
        conn.query_drop(format!("ALTER TABLE {table} DROP INDEX uq_namespace_key"))
            .expect("drop conflicting unique index");

        conn.query_drop(format!(
            "ALTER TABLE {agents} ADD UNIQUE KEY uq_agents_alias_prefix (alias(10))"
        ))
        .expect("add prefix alias index alongside the full index");
        let error = MariadbMemory::new("ci", &db_url, &schema, "memories", Some(5), false)
            .err()
            .expect("extra prefix alias index must be rejected");
        assert!(
            error
                .to_string()
                .contains("unexpected unique index `uq_agents_alias_prefix`"),
            "{error}"
        );
        conn.query_drop(format!(
            "ALTER TABLE {agents} DROP INDEX uq_agents_alias_prefix"
        ))
        .expect("drop prefix alias index");

        conn.query_drop(format!("ALTER TABLE {agents} DROP INDEX uq_agents_alias"))
            .expect("drop unique alias index");
        let error = MariadbMemory::new("ci", &db_url, &schema, "memories", Some(5), false)
            .err()
            .expect("missing unique alias index must be rejected");
        assert!(
            error.to_string().contains("unique index on `alias`"),
            "{error}"
        );

        let _ = conn.query_drop(format!("DROP DATABASE IF EXISTS `{schema}`"));
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_MARIADB_URL"]
    fn mariadb_rename_refuses_existing_alias_in_shared_agents() {
        let db_url = test_db_url();
        let schema = format!("zc_mem_rename_{}", Uuid::new_v4().simple());

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            let memory = MariadbMemory::new("ci", &db_url, &schema, "memories", Some(5), false)
                .expect("should initialize primary MariaDB table");
            let other = MariadbMemory::new(
                "ci-other",
                &db_url,
                &schema,
                "other_memories",
                Some(5),
                false,
            )
            .expect("should initialize second MariaDB table in the same database");

            let _source = memory.ensure_agent_uuid("source").await.unwrap();
            let destination = memory.ensure_agent_uuid("destination").await.unwrap();
            other
                .store_with_agent(
                    "dest_key",
                    "dest value",
                    MemoryCategory::Core,
                    None,
                    None,
                    None,
                    Some(&destination),
                )
                .await
                .unwrap();

            let error = memory
                .rename_agent("source", "destination")
                .await
                .expect_err("rename must refuse an alias that already has an identity");
            assert!(error.to_string().contains("already exists"), "{error}");
            assert_eq!(
                memory.ensure_agent_uuid("destination").await.unwrap(),
                destination
            );
            let entry = other
                .get_for_agent("dest_key", &destination)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(entry.agent_alias.as_deref(), Some("destination"));

            assert_eq!(memory.rename_agent("source", "renamed").await.unwrap(), 1);
        });

        drop(runtime);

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

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_MARIADB_URL"]
    fn mariadb_unscoped_store_requires_default_agent() {
        let db_url = test_db_url();
        let schema = format!("zc_mem_default_{}", Uuid::new_v4().simple());

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            let memory = MariadbMemory::new("ci", &db_url, &schema, "memories", Some(5), false)
                .expect("should initialize MariaDB memory backend");
            let mut conn = memory.pool.get_conn().expect("connect");
            conn.query_drop(format!(
                "DELETE FROM {} WHERE alias = 'default'",
                memory.qualified_agents
            ))
            .expect("delete default agent");
            drop(conn);

            let error = memory
                .store("no_default", "value", MemoryCategory::Core, None)
                .await
                .expect_err("store without a default agent must fail");
            assert!(
                error.to_string().contains("default agent"),
                "unexpected error: {error}"
            );
            assert_eq!(memory.count().await.unwrap(), 0);
        });

        drop(runtime);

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

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_MARIADB_URL"]
    fn mariadb_recall_time_bounds_compare_instants() {
        let db_url = test_db_url();
        let schema = format!("zc_mem_time_{}", Uuid::new_v4().simple());

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            let memory = MariadbMemory::new("ci", &db_url, &schema, "memories", Some(5), false)
                .expect("should initialize MariaDB memory backend");
            memory
                .store("time_key", "bounded", MemoryCategory::Core, None)
                .await
                .unwrap();
            let stored = memory.get("time_key").await.unwrap().unwrap().timestamp;
            let stored = DateTime::parse_from_rfc3339(&stored)
                .unwrap()
                .with_timezone(&Utc);

            let exact = stored.to_rfc3339_opts(SecondsFormat::Micros, true);
            let plus_two = stored
                .with_timezone(&FixedOffset::east_opt(2 * 3600).unwrap())
                .to_rfc3339_opts(SecondsFormat::Micros, false);
            let after =
                (stored + Duration::microseconds(1)).to_rfc3339_opts(SecondsFormat::Micros, true);

            for bound in [exact, plus_two] {
                let rows = memory
                    .recall("time_key", 5, None, Some(&bound), Some(&bound))
                    .await
                    .unwrap();
                assert!(
                    rows.iter().any(|entry| entry.key == "time_key"),
                    "bound {bound} should include the stored instant"
                );
            }

            let out_of_range = memory
                .recall("time_key", 5, None, Some(&after), None)
                .await
                .unwrap();
            assert!(out_of_range.is_empty());

            let error = memory
                .recall("time_key", 5, None, Some("not-a-date"), None)
                .await
                .expect_err("an invalid since bound must fail");
            assert!(error.to_string().contains("invalid `since` timestamp"));
        });

        drop(runtime);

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

    const PROMPT_KEYS: &[&str] = &[
        "user_msg",
        "user_msg_",
        "USER_MSG_abc",
        "\tuser_msg_abc\n",
        "\u{2003}USER_MSG_abc\u{a0}",
        " user_msg \u{3000}",
        "user_msg\u{85}",
        "userXmsg_abc",
        "user%msg_abc",
        "user_message",
        "user_msgs",
        "fact",
        "assistant_resp_abc",
        "üser_msg_abc",
        "uſer_msg_abc",
        "x user_msg_abc",
    ];

    #[test]
    fn autosave_whitespace_set_matches_rust_trim() {
        let expected: Vec<u32> = (0..=0x10_FFFF_u32)
            .filter(|code| char::from_u32(*code).is_some_and(char::is_whitespace))
            .collect();
        assert_eq!(TRIM_WHITESPACE, expected.as_slice());
    }

    #[test]
    fn autosave_key_pattern_matches_rust_predicate() {
        let pattern = regex::Regex::new(&autosave_key_pattern()).unwrap();
        for key in PROMPT_KEYS {
            assert_eq!(
                pattern.is_match(key),
                crate::is_user_autosave_key(key),
                "{key:?}"
            );
        }
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_MARIADB_URL"]
    fn mariadb_prompt_key_filter_matches_rust_predicate() {
        let db_url = test_db_url();
        let opts = Opts::from_url(&db_url).expect("test URL should parse");
        let pool = Pool::new(OptsBuilder::from_opts(opts)).expect("create pool");
        let mut conn = pool.get_conn().expect("connect to test MariaDB");
        // Same collation as the real `key` column.
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM \
               (SELECT CONVERT(:key USING utf8mb4) COLLATE utf8mb4_0900_bin AS `key`) m \
             WHERE TRUE{PROMPT_KEY_FILTER})"
        );
        for key in PROMPT_KEYS {
            let included: i64 = conn
                .exec_first(
                    &sql,
                    params! {
                        "key" => *key,
                        "autosave_key" => autosave_key_pattern(),
                    },
                )
                .unwrap()
                .unwrap();
            assert_eq!(included == 1, !crate::is_user_autosave_key(key), "{key:?}");
        }
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_MARIADB_URL"]
    fn mariadb_prompt_recall_excludes_autosaves_before_limit() {
        const FACT: &str = "orchid prefers shade";
        const RAW: &str = "orchid orchid orchid";
        const SESSION: Option<&str> = Some("prompt-session");

        let db_url = test_db_url();
        let schema = format!("zc_mem_prompt_{}", Uuid::new_v4().simple());

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            let memory = MariadbMemory::new("ci", &db_url, &schema, "memories", Some(5), false)
                .expect("should initialize MariaDB memory backend");
            let own = memory.ensure_agent_uuid("own").await.unwrap();
            let other = memory.ensure_agent_uuid("other").await.unwrap();
            let mem = &memory;
            let store = move |key: String,
                              content: &'static str,
                              category: MemoryCategory,
                              session: Option<&'static str>,
                              agent: String| {
                async move {
                    mem.store_with_agent(
                        &key,
                        content,
                        category,
                        session,
                        None,
                        None,
                        Some(&agent),
                    )
                    .await
                    .unwrap();
                }
            };

            // The fact is oldest, so every autosave outranks it on the
            // updated_at tie-break and fills an archival page.
            store(
                "plant_fact".into(),
                FACT,
                MemoryCategory::Core,
                SESSION,
                own.clone(),
            )
            .await;
            store(
                "other_agent_fact".into(),
                RAW,
                MemoryCategory::Core,
                SESSION,
                other.clone(),
            )
            .await;
            store(
                "other_session_fact".into(),
                RAW,
                MemoryCategory::Core,
                Some("other-session"),
                own.clone(),
            )
            .await;
            for _ in 0..48 {
                store(
                    format!("user_msg_{}", Uuid::new_v4()),
                    RAW,
                    MemoryCategory::Conversation,
                    SESSION,
                    own.clone(),
                )
                .await;
            }

            // Archival recall still returns autosaves and is crowded by them.
            let crowded = memory
                .recall("orchid", 5, SESSION, None, None)
                .await
                .unwrap();
            assert_eq!(crowded.len(), 5);
            assert!(crowded.iter().all(|e| crate::is_user_autosave_key(&e.key)));
            let archive = memory
                .recall_for_agents(&[&own], "orchid", 5, SESSION, None, None)
                .await
                .unwrap();
            assert_eq!(
                archive.iter().map(|e| &e.key).collect::<Vec<_>>(),
                crowded.iter().map(|e| &e.key).collect::<Vec<_>>()
            );
            let all = memory
                .recall_for_agents(&[&own], "orchid", 64, SESSION, None, None)
                .await
                .unwrap();
            assert_eq!(all.len(), 49);

            // Prompt recall filters before LIMIT, keeping session and agent scope.
            for query in ["orchid", "", "*", "   "] {
                for limit in [1, 5] {
                    let prompt = memory
                        .recall_for_prompt_for_agents(&[&own], query, limit, SESSION)
                        .await
                        .unwrap();
                    assert_eq!(
                        prompt.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(),
                        ["plant_fact"],
                        "query {query:?} limit {limit}"
                    );
                }
            }
            let peer = memory
                .recall_for_prompt_for_agents(&[&other], "orchid", 5, SESSION)
                .await
                .unwrap();
            assert_eq!(
                peer.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(),
                ["other_agent_fact"]
            );
            for unscoped in [
                memory
                    .recall_for_prompt("orchid", 5, SESSION)
                    .await
                    .unwrap(),
                memory
                    .recall_for_prompt_for_agents(&[], "orchid", 5, SESSION)
                    .await
                    .unwrap(),
            ] {
                let mut keys: Vec<_> = unscoped.iter().map(|e| e.key.as_str()).collect();
                keys.sort_unstable();
                assert_eq!(keys, ["other_agent_fact", "plant_fact"]);
            }
            assert!(
                memory
                    .recall_for_prompt("orchid", 0, SESSION)
                    .await
                    .unwrap()
                    .is_empty()
            );

            // Legacy key spellings normalize like `is_user_autosave_key`.
            for key in [
                "user_msg",
                "user_msg_",
                " USER_MSG_legacy ",
                "\tuser_msg_tab\n",
                "\u{2003}USER_MSG_unicode\u{a0}",
            ] {
                store(
                    key.into(),
                    RAW,
                    MemoryCategory::Conversation,
                    SESSION,
                    own.clone(),
                )
                .await;
            }
            for key in ["userXmsg_keep", "user_message", "assistant_resp_keep"] {
                store(key.into(), FACT, MemoryCategory::Core, SESSION, own.clone()).await;
            }
            for query in ["orchid", "*"] {
                let entries = memory
                    .recall_for_prompt_for_agents(&[&own], query, 64, SESSION)
                    .await
                    .unwrap();
                let mut keys: Vec<_> = entries.iter().map(|e| e.key.as_str()).collect();
                keys.sort_unstable();
                assert_eq!(
                    keys,
                    [
                        "assistant_resp_keep",
                        "plant_fact",
                        "userXmsg_keep",
                        "user_message"
                    ],
                    "query {query:?}"
                );
            }
            let archive = memory
                .recall_for_agents(&[&own], "orchid", 128, SESSION, None, None)
                .await
                .unwrap();
            assert_eq!(archive.len(), 57);
            assert_eq!(
                archive
                    .iter()
                    .filter(|e| crate::is_user_autosave_key(&e.key))
                    .count(),
                53
            );
        });

        drop(runtime);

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

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_MARIADB_URL"]
    fn mariadb_fresh_schema_acceptance() {
        let db_url = test_db_url();
        let schema = format!("zc_mem_schema_{}", Uuid::new_v4().simple());

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            let memory = MariadbMemory::new("ci", &db_url, &schema, "memories", Some(5), false)
                .expect("should initialize MariaDB memory backend");

            let mut conn = memory.pool.get_conn().expect("read fresh schema");
            let columns: Vec<(String, String, Option<String>)> = conn
                .exec(
                    "SELECT column_name, data_type, collation_name \
                     FROM information_schema.columns \
                     WHERE table_schema = :schema AND table_name = 'memories'",
                    params! { "schema" => schema.as_str() },
                )
                .expect("read columns");
            let columns: HashMap<String, (String, Option<String>)> = columns
                .into_iter()
                .map(|(name, data_type, collation)| {
                    (name.to_ascii_lowercase(), (data_type, collation))
                })
                .collect();
            for required in MEMORY_SCHEMA_COLUMNS {
                assert!(
                    columns.contains_key(*required),
                    "fresh schema is missing column {required}"
                );
            }
            for timestamp in TIMESTAMP_COLUMNS {
                assert_eq!(
                    columns[*timestamp].0.to_ascii_lowercase(),
                    "datetime",
                    "column {timestamp} must be DATETIME"
                );
            }
            for column in BINARY_COLLATION_COLUMNS {
                assert_eq!(
                    columns[*column].1.as_deref(),
                    Some("utf8mb4_0900_bin"),
                    "column {column} must use utf8mb4_0900_bin"
                );
            }
            assert_eq!(
                columns["content"].1.as_deref(),
                Some("utf8mb4_unicode_ci"),
                "content must stay case-insensitive"
            );

            let index_rows: Vec<(String, String)> = conn
                .exec(
                    "SELECT index_name, column_name FROM information_schema.statistics \
                     WHERE table_schema = :schema AND table_name = 'memories' \
                     ORDER BY index_name, seq_in_index",
                    params! { "schema" => schema.as_str() },
                )
                .expect("read indexes");
            let mut indexes: HashMap<String, Vec<String>> = HashMap::new();
            for (index, column) in index_rows {
                indexes
                    .entry(index.to_ascii_lowercase())
                    .or_default()
                    .push(column.to_ascii_lowercase());
            }
            assert_eq!(
                indexes["uq_memories_agent_key"],
                vec!["agent_id".to_string(), "key".to_string()]
            );
            assert_eq!(indexes["idx_memories_key"], vec!["key".to_string()]);
            assert_eq!(
                indexes["idx_memories_created_at"],
                vec!["created_at".to_string()]
            );
            assert_eq!(
                indexes["idx_memories_updated_at"],
                vec!["updated_at".to_string()]
            );
            drop(conn);

            memory
                .store("fresh_key", "fresh value", MemoryCategory::Core, None)
                .await
                .unwrap();
            let entry = memory.get("fresh_key").await.unwrap().unwrap();
            assert_eq!(entry.content, "fresh value");
            assert_eq!(entry.namespace, "default");
            assert!(entry.session_id.is_none());
            assert!(entry.importance.is_none());
            assert!(entry.tenant_id.is_none());
            assert!(entry.principal_id.is_none());
            assert!(entry.superseded_by.is_none());
            assert!(entry.kind.is_none());
            assert!(!entry.pinned);
        });

        drop(runtime);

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

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_MARIADB_URL"]
    fn mariadb_text_timestamp_schema_is_rejected() {
        let db_url = test_db_url();
        let schema = format!("zc_mem_text_time_{}", Uuid::new_v4().simple());

        let opts = Opts::from_url(&db_url).expect("test URL should parse");
        let pool = Pool::new(OptsBuilder::from_opts(opts)).expect("create pool");
        let mut conn = pool.get_conn().expect("connect to test MariaDB");
        conn.query_drop(format!("CREATE DATABASE `{schema}`"))
            .expect("create isolated database");
        conn.query_drop(format!(
            "CREATE TABLE `{schema}`.`memories` (
                id VARCHAR(64) NOT NULL PRIMARY KEY,
                `key` VARCHAR(255) COLLATE utf8mb4_0900_bin NOT NULL,
                content LONGTEXT NOT NULL,
                category VARCHAR(64) COLLATE utf8mb4_0900_bin NOT NULL,
                created_at VARCHAR(40) NOT NULL,
                updated_at VARCHAR(40) NOT NULL,
                session_id VARCHAR(255) COLLATE utf8mb4_0900_bin NULL,
                agent_id VARCHAR(64) COLLATE utf8mb4_0900_bin NULL,
                namespace VARCHAR(255) COLLATE utf8mb4_0900_bin NOT NULL DEFAULT 'default',
                importance DOUBLE NULL,
                superseded_by VARCHAR(64) NULL,
                pinned TINYINT(1) NOT NULL DEFAULT 0,
                tenant_id VARCHAR(255) COLLATE utf8mb4_0900_bin NULL,
                kind VARCHAR(32) NULL,
                principal_id VARCHAR(255) COLLATE utf8mb4_0900_bin NULL,
                UNIQUE KEY uq_memories_agent_key (agent_id, `key`),
                KEY idx_memories_key (`key`),
                KEY idx_memories_category (category),
                KEY idx_memories_session_id (session_id),
                KEY idx_memories_created_at (created_at),
                KEY idx_memories_updated_at (updated_at),
                KEY idx_memories_namespace (namespace)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci"
        ))
        .expect("create text-timestamp table");

        let error = MariadbMemory::new("ci", &db_url, &schema, "memories", Some(5), false)
            .err()
            .expect("text timestamps must be rejected");
        let message = format!("{error:#}");
        assert!(message.contains("DATETIME"), "{message}");
        assert!(message.contains("created_at"), "{message}");

        let _ = conn.query_drop(format!("DROP DATABASE IF EXISTS `{schema}`"));
    }

    fn information_schema_columns(
        conn: &mut mysql::PooledConn,
        schema: &str,
    ) -> Vec<(String, String)> {
        conn.exec(
            "SELECT column_name, column_type FROM information_schema.columns \
             WHERE table_schema = :schema AND table_name = 'memories' \
             ORDER BY ordinal_position",
            params! { "schema" => schema },
        )
        .expect("read legacy columns")
    }

    fn information_schema_indexes(
        conn: &mut mysql::PooledConn,
        schema: &str,
    ) -> Vec<(String, String)> {
        conn.exec(
            "SELECT index_name, column_name FROM information_schema.statistics \
             WHERE table_schema = :schema AND table_name = 'memories' \
             ORDER BY index_name, seq_in_index",
            params! { "schema" => schema },
        )
        .expect("read legacy indexes")
    }
}
