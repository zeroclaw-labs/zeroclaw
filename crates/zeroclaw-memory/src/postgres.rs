//! PostgreSQL-backed memory implementation.

use super::traits::{Memory, MemoryCategory, MemoryEntry, normalize_recent_recall_query};
use super::vector;
use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use parking_lot::{Mutex, RwLock};
use postgres::types::ToSql;
use postgres::{Client, GenericClient, IsolationLevel, NoTls, Row};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
use uuid::Uuid;
use zeroclaw_api::embedding::{EmbeddingIdentity, EmbeddingProvider};
use zeroclaw_api::session_keys::sanitize_session_key;
use zeroclaw_config::schema::SearchMode;

/// Maximum allowed connect timeout (seconds) to avoid unreasonable waits.
const POSTGRES_CONNECT_TIMEOUT_CAP_SECS: u64 = 300;

struct DropOnThread<T: Send + 'static>(Option<T>);

impl<T: Send + 'static> DropOnThread<T> {
    fn new(value: T) -> Self {
        Self(Some(value))
    }
    fn get(&self) -> &T {
        self.0.as_ref().expect("DropOnThread value already taken")
    }
}

impl<T: Send + 'static> Drop for DropOnThread<T> {
    fn drop(&mut self) {
        let Some(value) = self.0.take() else { return };
        // Wrap in ManuallyDrop so the value is NOT dropped on the current
        // thread if spawn fails — ManuallyDrop's own Drop is a no-op.
        let slot = std::mem::ManuallyDrop::new(value);
        if std::thread::Builder::new()
            .name("postgres-client-drop".to_string())
            .spawn(move || drop(std::mem::ManuallyDrop::into_inner(slot)))
            .is_err()
        {
            // The OS refused to spawn a thread. Intentionally leak the value
            // rather than drop it here: postgres::Client::drop calls
            // Runtime::block_on, which panics on a Tokio runtime thread.
            // A controlled leak is preferable to an unrecoverable panic.
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                "postgres-client-drop thread spawn failed; leaking client to avoid nested-runtime panic"
            );
            // `slot` is ManuallyDrop — T is intentionally not dropped.
        }
    }
}

#[derive(Clone)]
pub(crate) struct PostgresRecallSettings {
    pub search_mode: SearchMode,
    pub vector_weight: f32,
    pub keyword_weight: f32,
    pub query_prefix: Option<String>,
}

impl Default for PostgresRecallSettings {
    fn default() -> Self {
        Self {
            search_mode: SearchMode::default(),
            vector_weight: 0.7,
            keyword_weight: 0.3,
            query_prefix: None,
        }
    }
}

impl PostgresRecallSettings {
    pub(crate) fn from_memory_config(config: &zeroclaw_config::schema::MemoryConfig) -> Self {
        Self {
            search_mode: config.search_mode,
            vector_weight: config.vector_weight as f32,
            keyword_weight: config.keyword_weight as f32,
            query_prefix: config
                .embedding_query_prefix
                .clone()
                .filter(|prefix| !prefix.is_empty()),
        }
    }
}

pub(crate) type PostgresRecallSettingsSource =
    Arc<dyn Fn() -> PostgresRecallSettings + Send + Sync>;

pub(crate) fn static_recall_settings(
    settings: PostgresRecallSettings,
) -> PostgresRecallSettingsSource {
    let settings = Arc::new(settings);
    Arc::new(move || (*settings).clone())
}

#[derive(Clone)]
pub(crate) struct PostgresVectorOptions {
    pub enabled: bool,
    pub dimensions: usize,
    pub recall_settings: PostgresRecallSettingsSource,
    pub embedder: Arc<dyn EmbeddingProvider>,
    pub identity: Option<EmbeddingIdentity>,
}

impl Default for PostgresVectorOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            dimensions: 1536,
            recall_settings: static_recall_settings(PostgresRecallSettings::default()),
            embedder: Arc::new(zeroclaw_providers::embedding::NoopEmbedding),
            identity: None,
        }
    }
}

#[derive(Clone)]
struct VectorRuntime {
    embedder: Arc<dyn EmbeddingProvider>,
    identity: Option<EmbeddingIdentity>,
    ready: bool,
    column_dimensions: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EmbeddingColumnState {
    Missing,
    Vector(usize),
    Unsupported(String),
}

impl EmbeddingColumnState {
    fn is_vector(&self) -> bool {
        matches!(self, Self::Vector(_))
    }

    fn dimensions(&self) -> Option<usize> {
        match self {
            Self::Vector(dimensions) => Some(*dimensions),
            Self::Missing | Self::Unsupported(_) => None,
        }
    }
}

pub struct PostgresMemory {
    alias: String,
    client: DropOnThread<Arc<Mutex<Client>>>,
    qualified_table: String,
    qualified_agents: String,
    qualified_meta: String,
    schema: String,
    table: String,
    vector_enabled: bool,
    configured_vector_dimensions: usize,
    recall_settings: PostgresRecallSettingsSource,
    vector: Arc<RwLock<VectorRuntime>>,
}

impl PostgresMemory {
    pub fn new(
        alias: &str,
        db_url: &str,
        schema: &str,
        table: &str,
        connect_timeout_secs: Option<u64>,
        pgvector_enabled: Option<bool>,
        pgvector_dimensions: Option<usize>,
    ) -> Result<Self> {
        let options = PostgresVectorOptions {
            enabled: pgvector_enabled.unwrap_or(false),
            dimensions: pgvector_dimensions.unwrap_or(1536),
            ..PostgresVectorOptions::default()
        };
        Self::new_with_options(alias, db_url, schema, table, connect_timeout_secs, options)
    }

    pub(crate) fn new_with_options(
        alias: &str,
        db_url: &str,
        schema: &str,
        table: &str,
        connect_timeout_secs: Option<u64>,
        options: PostgresVectorOptions,
    ) -> Result<Self> {
        validate_identifier(schema, "storage schema")?;
        validate_identifier(table, "storage table")?;

        let schema_ident = quote_identifier(schema);
        let table_ident = quote_identifier(table);
        let qualified_table = format!("{schema_ident}.{table_ident}");
        let qualified_agents = format!("{schema_ident}.agents");
        let qualified_meta = format!("{schema_ident}.memory_meta");

        let initial_recall_settings = (options.recall_settings)();
        if !options.enabled && !matches!(initial_recall_settings.search_mode, SearchMode::Bm25) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "search_mode": format!("{:?}", initial_recall_settings.search_mode),
                    })),
                "storage.postgres vector_enabled=false; semantic recall is disabled and the backend stays keyword-only. Set [storage.postgres.<alias>].vector_enabled = true and configure an embedding provider to enable vector recall"
            );
        }

        let embedder_dimensions = options.embedder.dimensions();
        let context = VectorInitContext {
            schema: schema.to_string(),
            table: table.to_string(),
            schema_ident,
            qualified_table: qualified_table.clone(),
            qualified_meta: qualified_meta.clone(),
            vector_enabled: options.enabled,
            configured_dimensions: options.dimensions,
            embedder_dimensions,
            identity: options.identity.clone(),
        };
        let (client, vector_init) =
            Self::initialize_client(db_url.to_string(), connect_timeout_secs, context)?;

        let identity = options.identity;
        let vector = VectorRuntime {
            embedder: options.embedder,
            identity,
            ready: vector_init.ready,
            column_dimensions: vector_init.column_dimensions,
        };

        Ok(Self {
            alias: alias.to_string(),
            client: DropOnThread::new(Arc::new(Mutex::new(client))),
            qualified_table,
            qualified_agents,
            qualified_meta,
            schema: schema.to_string(),
            table: table.to_string(),
            vector_enabled: options.enabled,
            configured_vector_dimensions: options.dimensions,
            recall_settings: options.recall_settings,
            vector: Arc::new(RwLock::new(vector)),
        })
    }

    fn initialize_client(
        db_url: String,
        connect_timeout_secs: Option<u64>,
        context: VectorInitContext,
    ) -> Result<(Client, VectorInitResult)> {
        let init_handle = std::thread::Builder::new()
            .name("postgres-memory-init".to_string())
            .spawn(move || -> Result<(Client, VectorInitResult)> {
                let mut config: postgres::Config = db_url
                    .parse()
                    .context("invalid PostgreSQL connection URL")?;

                if let Some(timeout_secs) = connect_timeout_secs {
                    let bounded = timeout_secs.min(POSTGRES_CONNECT_TIMEOUT_CAP_SECS);
                    config.connect_timeout(Duration::from_secs(bounded));
                }

                let mut client = config
                    .connect(NoTls)
                    .context("failed to connect to PostgreSQL memory backend")?;

                Self::init_schema(&mut client, &context.schema_ident, &context.qualified_table)?;
                zeroclaw_config::schema::v2::migrate_postgres_memory_to_v3(
                    &mut client,
                    &context.schema_ident,
                    &context.qualified_table,
                )?;
                // The synchronous postgres client uses block_on internally,
                // so pgvector setup must also stay on this plain OS thread —
                // calling it from a Tokio runtime thread panics.
                let init_result = if context.vector_enabled {
                    Self::initialize_vector_state(&mut client, &context)
                } else {
                    Self::mark_vectors_stale_if_meta_exists(
                        &mut client,
                        &context.schema,
                        &context.qualified_meta,
                        &context.table,
                    );
                    VectorInitResult {
                        ready: false,
                        column_dimensions: None,
                    }
                };
                Ok((client, init_result))
            })
            .context("failed to spawn PostgreSQL initializer thread")?;

        init_handle.join().map_err(|_| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                "PostgreSQL initializer thread panicked"
            );
            anyhow::Error::msg("PostgreSQL initializer thread panicked")
        })?
    }

    fn initialize_vector_state(
        client: &mut Client,
        context: &VectorInitContext,
    ) -> VectorInitResult {
        let schema = context.schema.as_str();
        let table = context.table.as_str();
        let qualified_table = context.qualified_table.as_str();
        let qualified_meta = context.qualified_meta.as_str();
        let configured_dimensions = context.configured_dimensions;
        let embedder_dimensions = context.embedder_dimensions;
        let identity = context.identity.as_ref();
        let extension_ok = match client.batch_execute("CREATE EXTENSION IF NOT EXISTS vector") {
            Ok(()) => true,
            Err(error) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{error}")})),
                    "storage.postgres vector_enabled=true but the pgvector extension is unavailable or cannot be installed; vector recall disabled (keyword-only). Install pgvector and grant CREATE EXTENSION, or set vector_enabled=false"
                );
                false
            }
        };

        if extension_ok {
            // Preserve the legacy additive metadata columns alongside the
            // vector column. Failures are logged and the column is verified
            // from the catalog below instead of being assumed present.
            for (column, statement) in [
                (
                    "namespace",
                    format!(
                        "ALTER TABLE {qualified_table} ADD COLUMN IF NOT EXISTS namespace TEXT DEFAULT 'default'"
                    ),
                ),
                (
                    "importance",
                    format!(
                        "ALTER TABLE {qualified_table} ADD COLUMN IF NOT EXISTS importance REAL"
                    ),
                ),
                (
                    "embedding",
                    format!(
                        "ALTER TABLE {qualified_table} ADD COLUMN IF NOT EXISTS embedding vector({configured_dimensions})"
                    ),
                ),
            ] {
                if let Err(error) = client.batch_execute(&statement) {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({
                                "column": column,
                                "error": format!("{error}"),
                            })),
                        "storage.postgres vector setup: additive DDL statement failed; column availability will be verified from the catalog"
                    );
                }
            }
            if let Err(error) = Self::ensure_memory_index(
                client,
                qualified_table,
                "idx_namespace",
                "idx_memories_namespace",
                "(namespace)",
            ) {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{error}")})),
                    "storage.postgres vector setup: namespace index DDL failed"
                );
            }
        }

        let meta_ok = match client.batch_execute(&format!(
            "CREATE TABLE IF NOT EXISTS {qualified_meta} (
                key   TEXT PRIMARY KEY,
                value TEXT NOT NULL
            )"
        )) {
            Ok(()) => true,
            Err(error) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"error": format!("{error}")})),
                    "storage.postgres vector setup: could not create embedding metadata table; vector recall disabled (keyword-only)"
                );
                false
            }
        };

        let column_state = if extension_ok {
            match Self::inspect_embedding_column(client, schema, table) {
                Ok(state) => state,
                Err(error) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": format!("{error}")})),
                        "storage.postgres vector setup: could not inspect embedding column; vector recall disabled (keyword-only)"
                    );
                    EmbeddingColumnState::Missing
                }
            }
        } else {
            EmbeddingColumnState::Missing
        };

        let identity_ok = match identity {
            Some(identity) if meta_ok => {
                match Self::reconcile_identity_on_client(
                    client,
                    qualified_meta,
                    qualified_table,
                    table,
                    column_state.is_vector(),
                    identity,
                ) {
                    Ok(()) => true,
                    Err(error) => {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({"error": format!("{error}")})),
                            "storage.postgres vector setup: embedding identity reconciliation failed; vector recall disabled (keyword-only)"
                        );
                        false
                    }
                }
            }
            Some(_) => false,
            None => false,
        };

        let ready = if extension_ok {
            Self::evaluate_vector_ready(
                configured_dimensions,
                embedder_dimensions,
                &column_state,
                meta_ok,
                identity_ok,
            )
        } else {
            false
        };

        VectorInitResult {
            ready,
            column_dimensions: column_state.dimensions(),
        }
    }

    fn evaluate_vector_ready(
        configured_dimensions: usize,
        embedder_dimensions: usize,
        column_state: &EmbeddingColumnState,
        meta_ok: bool,
        identity_ok: bool,
    ) -> bool {
        if embedder_dimensions == 0 {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                "storage.postgres vector_enabled=true but no effective embedding provider is configured; vector recall disabled (keyword-only). Configure [memory] embedding_provider/embedding_model or set vector_enabled=false"
            );
            return false;
        }
        if configured_dimensions == 0 || configured_dimensions != embedder_dimensions {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "configured_vector_dimensions": configured_dimensions,
                        "embedder_dimensions": embedder_dimensions,
                    })),
                "storage.postgres vector_dimensions does not match the embedder dimensions; vector recall disabled (keyword-only). Set storage.postgres.<alias>.vector_dimensions = memory.embedding_dimensions (or update the embedding route dimensions) and retry"
            );
            return false;
        }
        match column_state {
            EmbeddingColumnState::Missing => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    "storage.postgres vector_enabled=true but the embedding column is missing; vector recall disabled (keyword-only). Install pgvector and ensure the backend can ALTER TABLE, then restart"
                );
                return false;
            }
            EmbeddingColumnState::Unsupported(declared) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "actual_type": declared,
                            "expected_dimensions": embedder_dimensions,
                        })),
                    "storage.postgres embedding column is not a typed pgvector column; vector recall disabled (keyword-only). Recreate it as vector(N) offline and run `zeroclaw memory reindex`"
                );
                return false;
            }
            EmbeddingColumnState::Vector(actual_dimensions)
                if *actual_dimensions != embedder_dimensions =>
            {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "actual_dimensions": actual_dimensions,
                            "expected_dimensions": embedder_dimensions,
                        })),
                    "storage.postgres embedding column dimensions do not match the embedder; vector recall disabled (keyword-only). Migrate the column offline (drop and re-add `embedding vector(N)` with the expected dimension, then run `zeroclaw memory reindex`) or restore the matching embedding model"
                );
                return false;
            }
            EmbeddingColumnState::Vector(_) => {}
        }
        if !meta_ok || !identity_ok {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                "storage.postgres embedding identity metadata could not be reconciled; vector recall disabled (keyword-only). Check permissions on the memory_meta table and retry"
            );
            return false;
        }
        true
    }

    fn inspect_embedding_column(
        client: &mut Client,
        schema: &str,
        table: &str,
    ) -> Result<EmbeddingColumnState> {
        let row = client.query_opt(
            "
            SELECT format_type(a.atttypid, a.atttypmod)
            FROM pg_attribute a
            JOIN pg_class c ON c.oid = a.attrelid
            JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = $1
              AND c.relname = $2
              AND a.attname = 'embedding'
              AND a.attnum > 0
              AND NOT a.attisdropped
            ",
            &[&schema, &table],
        )?;
        Ok(match row {
            Some(row) => parse_embedding_column_type(&row.get::<_, String>(0)),
            None => EmbeddingColumnState::Missing,
        })
    }

    fn identity_meta_keys(table: &str) -> [String; 3] {
        [
            format!("{table}:embedding_provider"),
            format!("{table}:embedding_model"),
            format!("{table}:embedding_dimensions"),
        ]
    }

    fn stale_meta_key(table: &str) -> String {
        format!("{table}:vectors_stale")
    }

    fn identity_from_meta_rows(
        table: &str,
        rows: impl IntoIterator<Item = (String, String)>,
    ) -> Option<EmbeddingIdentity> {
        let keys = Self::identity_meta_keys(table);
        let mut provider = None;
        let mut model = None;
        let mut dimensions = None;
        for (key, value) in rows {
            if key == keys[0] {
                provider = Some(value);
            } else if key == keys[1] {
                model = Some(value);
            } else if key == keys[2] {
                dimensions = value.parse::<usize>().ok();
            }
        }
        match (provider, model, dimensions) {
            (Some(provider), Some(model), Some(dimensions)) => Some(EmbeddingIdentity {
                provider,
                model,
                dimensions,
            }),
            _ => None,
        }
    }

    fn lock_identity_guard_tx(
        tx: &mut postgres::Transaction<'_>,
        qualified_meta: &str,
        table: &str,
    ) -> Result<()> {
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtext($1), hashtext($2))",
            &[&qualified_meta, &table],
        )?;
        Ok(())
    }

    fn stored_embedding_identity_for_update_tx(
        tx: &mut postgres::Transaction<'_>,
        qualified_meta: &str,
        table: &str,
    ) -> Result<Option<EmbeddingIdentity>> {
        let keys = Self::identity_meta_keys(table).to_vec();
        let rows = tx.query(
            &format!(
                "SELECT key, value FROM {qualified_meta} WHERE key = ANY($1) ORDER BY key FOR UPDATE"
            ),
            &[&keys],
        )?;
        Ok(Self::identity_from_meta_rows(
            table,
            rows.into_iter()
                .map(|row| (row.get::<_, String>(0), row.get::<_, String>(1))),
        ))
    }

    fn stored_embedding_identity_on_client(
        client: &mut Client,
        qualified_meta: &str,
        table: &str,
    ) -> Result<Option<EmbeddingIdentity>> {
        let keys = Self::identity_meta_keys(table).to_vec();
        let rows = client.query(
            &format!("SELECT key, value FROM {qualified_meta} WHERE key = ANY($1) ORDER BY key"),
            &[&keys],
        )?;
        Ok(Self::identity_from_meta_rows(
            table,
            rows.into_iter()
                .map(|row| (row.get::<_, String>(0), row.get::<_, String>(1))),
        ))
    }

    fn write_identity_rows_tx(
        tx: &mut postgres::Transaction<'_>,
        qualified_meta: &str,
        table: &str,
        identity: &EmbeddingIdentity,
    ) -> Result<()> {
        let stmt = format!(
            "INSERT INTO {qualified_meta} (key, value) VALUES ($1, $2) \
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value"
        );
        let keys = Self::identity_meta_keys(table);
        let values = [
            identity.provider.clone(),
            identity.model.clone(),
            identity.dimensions.to_string(),
        ];
        for (key, value) in keys.into_iter().zip(values) {
            tx.execute(&stmt, &[&key, &value])?;
        }
        Ok(())
    }

    fn vectors_marked_stale_tx(
        tx: &mut postgres::Transaction<'_>,
        qualified_meta: &str,
        table: &str,
    ) -> Result<bool> {
        let key = Self::stale_meta_key(table);
        let row = tx.query_opt(
            &format!("SELECT value FROM {qualified_meta} WHERE key = $1 FOR UPDATE"),
            &[&key],
        )?;
        Ok(row.is_some_and(|row| row.get::<_, String>(0) != "0"))
    }

    fn clear_vectors_marked_stale_tx(
        tx: &mut postgres::Transaction<'_>,
        qualified_meta: &str,
        table: &str,
    ) -> Result<()> {
        let key = Self::stale_meta_key(table);
        tx.execute(
            &format!("DELETE FROM {qualified_meta} WHERE key = $1"),
            &[&key],
        )?;
        Ok(())
    }

    fn mark_vectors_stale_tx(
        tx: &mut postgres::Transaction<'_>,
        qualified_meta: &str,
        table: &str,
    ) -> Result<()> {
        let key = Self::stale_meta_key(table);
        tx.execute(
            &format!(
                "INSERT INTO {qualified_meta} (key, value) VALUES ($1, '1') \
                 ON CONFLICT (key) DO UPDATE SET value = '1'"
            ),
            &[&key],
        )?;
        Ok(())
    }

    fn inspect_embedding_column_tx(
        tx: &mut postgres::Transaction<'_>,
        schema: &str,
        table: &str,
    ) -> Result<EmbeddingColumnState> {
        let row = tx.query_opt(
            "
            SELECT format_type(a.atttypid, a.atttypmod)
            FROM pg_attribute a
            JOIN pg_class c ON c.oid = a.attrelid
            JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = $1
              AND c.relname = $2
              AND a.attname = 'embedding'
              AND a.attnum > 0
              AND NOT a.attisdropped
            ",
            &[&schema, &table],
        )?;
        Ok(match row {
            Some(row) => parse_embedding_column_type(&row.get::<_, String>(0)),
            None => EmbeddingColumnState::Missing,
        })
    }

    fn vectors_marked_stale_on_transaction(
        tx: &mut postgres::Transaction<'_>,
        qualified_meta: &str,
        table: &str,
    ) -> Result<bool> {
        let key = Self::stale_meta_key(table);
        let row = tx.query_opt(
            &format!("SELECT value FROM {qualified_meta} WHERE key = $1"),
            &[&key],
        )?;
        Ok(row.is_some_and(|row| row.get::<_, String>(0) != "0"))
    }

    fn stored_embedding_identity_on_transaction(
        tx: &mut postgres::Transaction<'_>,
        qualified_meta: &str,
        table: &str,
    ) -> Result<Option<EmbeddingIdentity>> {
        let keys = Self::identity_meta_keys(table).to_vec();
        let rows = tx.query(
            &format!("SELECT key, value FROM {qualified_meta} WHERE key = ANY($1) ORDER BY key"),
            &[&keys],
        )?;
        Ok(Self::identity_from_meta_rows(
            table,
            rows.into_iter()
                .map(|row| (row.get::<_, String>(0), row.get::<_, String>(1))),
        ))
    }

    fn mark_vectors_stale_if_meta_exists(
        client: &mut Client,
        schema: &str,
        qualified_meta: &str,
        table: &str,
    ) {
        let exists = match client.query_one(
            "SELECT EXISTS (
                SELECT 1 FROM pg_class c
                JOIN pg_namespace n ON n.oid = c.relnamespace
                WHERE n.nspname = $1
                  AND c.relname = 'memory_meta'
                  AND c.relkind IN ('r', 'p')
            )",
            &[&schema],
        ) {
            Ok(row) => row.get::<_, bool>(0),
            Err(error) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{error}")})),
                    "storage.postgres vector_enabled=false: could not check whether embedding metadata exists; skipping stale-vector marker"
                );
                return;
            }
        };
        if !exists {
            return;
        }
        let key = Self::stale_meta_key(table);
        if let Err(error) = client.execute(
            &format!(
                "INSERT INTO {qualified_meta} (key, value) VALUES ($1, '1') \
                 ON CONFLICT (key) DO UPDATE SET value = '1'"
            ),
            &[&key],
        ) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": format!("{error}")})),
                "storage.postgres vector_enabled=false: could not mark existing vectors stale for later rebuild"
            );
        }
    }

    fn reconcile_identity_on_client(
        client: &mut Client,
        qualified_meta: &str,
        qualified_table: &str,
        table: &str,
        column_exists: bool,
        identity: &EmbeddingIdentity,
    ) -> Result<()> {
        let mut tx = client.transaction()?;
        Self::lock_identity_guard_tx(&mut tx, qualified_meta, table)?;
        let stored = Self::stored_embedding_identity_for_update_tx(&mut tx, qualified_meta, table)?;
        let stale = Self::vectors_marked_stale_tx(&mut tx, qualified_meta, table)?;
        let identity_changed = stored.as_ref().is_some_and(|stored| stored != identity);
        if stored.is_none() && !stale {
            Self::write_identity_rows_tx(&mut tx, qualified_meta, table, identity)?;
            tx.commit()?;
            return Ok(());
        }
        if stored.as_ref() == Some(identity) && !stale {
            tx.commit()?;
            return Ok(());
        }
        let cleared = if column_exists && (identity_changed || stale) {
            usize::try_from(tx.execute(
                &format!(
                    "UPDATE {qualified_table} SET embedding = NULL WHERE embedding IS NOT NULL"
                ),
                &[],
            )?)
            .unwrap_or(0)
        } else {
            0
        };
        if stored.is_none() || identity_changed {
            Self::write_identity_rows_tx(&mut tx, qualified_meta, table, identity)?;
        }
        if stale {
            Self::clear_vectors_marked_stale_tx(&mut tx, qualified_meta, table)?;
        }
        tx.commit()?;
        if identity_changed {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "stored_identity": stored.map(|stored| stored.to_string()),
                        "current_identity": identity.to_string(),
                        "vectors_cleared": cleared,
                    })),
                "storage.postgres embedding identity changed; stored vectors cleared (content retained). Run `zeroclaw memory reindex` to rebuild vectors"
            );
        } else if stale {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "current_identity": identity.to_string(),
                        "vectors_cleared": cleared,
                    })),
                "storage.postgres vectors were marked stale while vector recall was disabled; stored vectors cleared (content retained). Run `zeroclaw memory reindex` to rebuild vectors"
            );
        }
        Ok(())
    }

    pub fn stored_embedding_identity(&self) -> Result<Option<EmbeddingIdentity>> {
        if !self.vector_enabled {
            return Ok(None);
        }
        let client = self.client.get().clone();
        let qualified_meta = self.qualified_meta.clone();
        let table = self.table.clone();
        run_sync_on_os_thread(move || {
            let mut client = client.lock();
            Self::stored_embedding_identity_on_client(&mut client, &qualified_meta, &table)
        })
    }

    pub fn record_embedding_identity(&self, identity: &EmbeddingIdentity) -> Result<()> {
        if !self.vector_enabled {
            return Ok(());
        }
        let client = self.client.get().clone();
        let qualified_meta = self.qualified_meta.clone();
        let table = self.table.clone();
        let identity = identity.clone();
        run_sync_on_os_thread(move || {
            let mut client = client.lock();
            let mut tx = client.transaction()?;
            Self::lock_identity_guard_tx(&mut tx, &qualified_meta, &table)?;
            Self::write_identity_rows_tx(&mut tx, &qualified_meta, &table, &identity)?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn invalidate_embeddings_for_identity_change(
        &self,
        new_identity: &EmbeddingIdentity,
    ) -> Result<usize> {
        if !self.vector_enabled {
            return Ok(0);
        }
        let client = self.client.get().clone();
        let qualified_meta = self.qualified_meta.clone();
        let qualified_table = self.qualified_table.clone();
        let schema = self.schema.clone();
        let table = self.table.clone();
        let new_identity = new_identity.clone();
        run_sync_on_os_thread(move || {
            let mut client = client.lock();
            let column_state = Self::inspect_embedding_column(&mut client, &schema, &table)?;
            let mut tx = client.transaction()?;
            Self::lock_identity_guard_tx(&mut tx, &qualified_meta, &table)?;
            let cleared = if column_state.is_vector() {
                usize::try_from(tx.execute(
                    &format!(
                        "UPDATE {qualified_table} SET embedding = NULL WHERE embedding IS NOT NULL"
                    ),
                    &[],
                )?)
                .unwrap_or(0)
            } else {
                0
            };
            Self::write_identity_rows_tx(&mut tx, &qualified_meta, &table, &new_identity)?;
            Self::clear_vectors_marked_stale_tx(&mut tx, &qualified_meta, &table)?;
            tx.commit()?;
            Ok(cleared)
        })
    }

    pub fn vector_ready(&self) -> bool {
        self.vector.read().ready
    }

    pub fn embedder_dimensions(&self) -> usize {
        self.vector.read().embedder.dimensions()
    }

    /// Swap the live embedder and revalidate column dimensions and embedding
    /// identity against the database. Keeps the backend usable (keyword-only)
    /// when the new configuration cannot use the existing vector column.
    pub fn swap_embedder(
        &self,
        embedder: Arc<dyn EmbeddingProvider>,
        identity: Option<EmbeddingIdentity>,
    ) {
        let embedder_dimensions = embedder.dimensions();
        let mut next_column_dimensions = None;
        let ready = if self.vector_enabled {
            let client = self.client.get().clone();
            let schema = self.schema.clone();
            let table = self.table.clone();
            let qualified_table = self.qualified_table.clone();
            let qualified_meta = self.qualified_meta.clone();
            let configured_dimensions = self.configured_vector_dimensions;
            let identity_for_check = identity.clone();
            match run_sync_on_os_thread(move || -> Result<(bool, Option<usize>)> {
                let mut client = client.lock();
                let column_state = match Self::inspect_embedding_column(
                    &mut client,
                    &schema,
                    &table,
                ) {
                    Ok(state) => state,
                    Err(error) => {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": format!("{error}")})),
                            "storage.postgres embedder refresh: could not inspect embedding column; vector recall disabled (keyword-only)"
                        );
                        return Ok((false, None));
                    }
                };
                let meta_ok = match client.batch_execute(&format!(
                    "CREATE TABLE IF NOT EXISTS {qualified_meta} (
                        key   TEXT PRIMARY KEY,
                        value TEXT NOT NULL
                    )"
                )) {
                    Ok(()) => true,
                    Err(error) => {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({"error": format!("{error}")})),
                            "storage.postgres embedder refresh: could not ensure embedding metadata table"
                        );
                        false
                    }
                };
                let identity_ok = match identity_for_check.as_ref() {
                    Some(identity) if meta_ok => {
                        match Self::reconcile_identity_on_client(
                            &mut client,
                            &qualified_meta,
                            &qualified_table,
                            &table,
                            column_state.is_vector(),
                            identity,
                        ) {
                            Ok(()) => true,
                            Err(error) => {
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Note
                                    )
                                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                                    .with_attrs(::serde_json::json!({"error": format!("{error}")})),
                                    "storage.postgres embedder refresh: embedding identity reconciliation failed; vector recall disabled (keyword-only)"
                                );
                                false
                            }
                        }
                    }
                    Some(_) => false,
                    None => false,
                };
                let ready = Self::evaluate_vector_ready(
                    configured_dimensions,
                    embedder_dimensions,
                    &column_state,
                    meta_ok,
                    identity_ok,
                );
                Ok((ready, column_state.dimensions()))
            }) {
                Ok((ready, column_dimensions)) => {
                    next_column_dimensions = column_dimensions;
                    ready
                }
                Err(error) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({"error": format!("{error}")})),
                        "storage.postgres embedder refresh failed; vector recall disabled (keyword-only)"
                    );
                    false
                }
            }
        } else {
            false
        };

        let mut state = self.vector.write();
        state.embedder = embedder;
        state.identity = identity;
        state.ready = ready;
        state.column_dimensions = next_column_dimensions;
    }

    fn ensure_memory_index(
        client: &mut Client,
        qualified_table: &str,
        suffix: &str,
        legacy_name: &str,
        definition: &str,
    ) -> Result<()> {
        // Index names are schema-scoped in PostgreSQL, so multiple memory
        // tables in one schema need hashed names. Keep an existing legacy
        // index on this table instead of creating a duplicate.
        let index_name: String = client
            .query_one(
                "SELECT left('zc_mem_' || md5($1) || '_' || $2, 63)",
                &[&qualified_table, &suffix],
            )?
            .get(0);
        let exists: bool = client
            .query_one(
                "SELECT EXISTS (
                    SELECT 1
                    FROM pg_index i
                    JOIN pg_class c ON c.oid = i.indexrelid
                    WHERE i.indrelid = $1::text::regclass
                      AND c.relname IN ($2, $3)
                )",
                &[&qualified_table, &legacy_name, &index_name],
            )?
            .get(0);
        if exists {
            return Ok(());
        }
        client.batch_execute(&format!(
            "CREATE INDEX IF NOT EXISTS {} ON {qualified_table}{definition}",
            quote_identifier(&index_name)
        ))?;
        Ok(())
    }

    fn init_schema(client: &mut Client, schema_ident: &str, qualified_table: &str) -> Result<()> {
        client.batch_execute(&format!(
            "
            CREATE SCHEMA IF NOT EXISTS {schema_ident};

            CREATE TABLE IF NOT EXISTS {qualified_table} (
                id TEXT PRIMARY KEY,
                key TEXT NOT NULL,
                content TEXT NOT NULL,
                category TEXT NOT NULL,
                created_at TIMESTAMPTZ NOT NULL,
                updated_at TIMESTAMPTZ NOT NULL,
                session_id TEXT
            );
            -- Composite (agent_id, key) uniqueness lands in the V3 migration
            -- once the `agent_id` column is added and backfilled.
            "
        ))?;

        for (suffix, legacy_name, definition) in [
            ("idx_category", "idx_memories_category", "(category)"),
            ("idx_session_id", "idx_memories_session_id", "(session_id)"),
            (
                "idx_updated_at",
                "idx_memories_updated_at",
                "(updated_at DESC)",
            ),
            (
                "idx_content_fts",
                "idx_memories_content_fts",
                " USING gin(to_tsvector('simple', content))",
            ),
            (
                "idx_key_fts",
                "idx_memories_key_fts",
                " USING gin(to_tsvector('simple', key))",
            ),
        ] {
            Self::ensure_memory_index(client, qualified_table, suffix, legacy_name, definition)?;
        }

        Self::migrate_session_ids_to_sanitized(client, qualified_table)?;

        Ok(())
    }

    fn migrate_session_ids_to_sanitized(client: &mut Client, qualified_table: &str) -> Result<()> {
        let select = format!(
            "SELECT DISTINCT session_id FROM {qualified_table} WHERE session_id IS NOT NULL"
        );
        let rows = client.query(&select, &[])?;
        let distinct: Vec<String> = rows.iter().map(|r| r.get(0)).collect();

        let rewrites = Self::compute_session_id_rewrites(&distinct);
        if rewrites.is_empty() {
            return Ok(());
        }

        let update = format!("UPDATE {qualified_table} SET session_id = $1 WHERE session_id = $2");
        let stmt = client.prepare(&update)?;
        for (old, new) in &rewrites {
            client.execute(&stmt, &[new, old])?;
        }

        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"rewritten": rewrites.len()})),
            "Normalized session_id values in memories table to sanitized form"
        );

        Ok(())
    }

    /// Pure plan of `(old, new)` `session_id` rewrites for the rows whose
    /// stored value differs from its sanitized form. Extracted from
    /// `migrate_session_ids_to_sanitized` so the rewrite logic is
    /// unit-testable without a live PostgreSQL instance.
    fn compute_session_id_rewrites(distinct: &[String]) -> Vec<(String, String)> {
        distinct
            .iter()
            .filter_map(|old| {
                let new = sanitize_session_key(old);
                if new == *old {
                    None
                } else {
                    Some((old.clone(), new))
                }
            })
            .collect()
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

    fn row_to_entry(row: &Row) -> Result<MemoryEntry> {
        // Named access is used throughout so row_to_entry is immune to SELECT
        // column reordering and does not depend on matching the DDL ordering.
        let timestamp: DateTime<Utc> = row.get("created_at");

        Ok(MemoryEntry {
            principal_id: None,
            id: row.get("id"),
            key: row.get("key"),
            content: row.get("content"),
            category: Self::parse_category(&row.get::<_, String>("category")),
            timestamp: timestamp.to_rfc3339(),
            session_id: row.get("session_id"),
            score: row.try_get("score").ok(),
            namespace: row
                .try_get::<_, String>("namespace")
                .unwrap_or_else(|_| "default".into()),
            importance: row.try_get("importance").ok(),
            superseded_by: None,
            kind: None,
            pinned: false,
            tenant_id: None,
            agent_alias: row.try_get("agent_alias").ok(),
            agent_id: row.try_get("agent_id").ok(),
        })
    }

    fn embedding_literal_for_dimensions(
        embedding: &[f32],
        expected_dimensions: usize,
    ) -> Result<String> {
        if embedding.len() != expected_dimensions {
            anyhow::bail!(
                "embedding provider returned {} dimensions, expected {expected_dimensions}",
                embedding.len()
            );
        }
        vector::pgvector_literal(embedding)
            .ok_or_else(|| anyhow::Error::msg("embedding contains non-finite values or is empty"))
    }

    fn build_keyword_recall_sql(
        qualified_table: &str,
        qualified_agents: &str,
        scope_clause: &str,
    ) -> String {
        format!(
            "
            SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, a.alias AS agent_alias, m.agent_id,
                   (
                     CASE WHEN to_tsvector('simple', m.key) @@ plainto_tsquery('simple', $1)
                       THEN ts_rank_cd(to_tsvector('simple', m.key), plainto_tsquery('simple', $1)) * 2.0
                       ELSE 0.0 END +
                     CASE WHEN to_tsvector('simple', m.content) @@ plainto_tsquery('simple', $1)
                       THEN ts_rank_cd(to_tsvector('simple', m.content), plainto_tsquery('simple', $1))
                       ELSE 0.0 END
                   ) AS score
            FROM {qualified_table} m
            LEFT JOIN {qualified_agents} a ON a.id = m.agent_id
            WHERE ($1 = '' OR to_tsvector('simple', m.key || ' ' || m.content) @@ plainto_tsquery('simple', $1))
              {scope_clause}
            ORDER BY score DESC, m.updated_at DESC
            LIMIT $3
            "
        )
    }

    fn query_keyword_entries(
        client: &mut impl GenericClient,
        sql: &str,
        query: &str,
        sid: Option<&str>,
        limit_i64: i64,
        allowed: &[String],
        category: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        let mut params: Vec<&(dyn ToSql + Sync)> = vec![&query, &sid, &limit_i64];
        if !allowed.is_empty() {
            params.push(&allowed);
        }
        if category.is_some() {
            params.push(&category);
        }
        if since.is_some() {
            params.push(&since);
        }
        if until.is_some() {
            params.push(&until);
        }
        let rows = client.query(sql, &params)?;
        rows.iter().map(Self::row_to_entry).collect()
    }

    fn build_vector_recall_sql(
        qualified_table: &str,
        qualified_agents: &str,
        scope_clause: &str,
    ) -> String {
        format!(
            "
            SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, a.alias AS agent_alias, m.agent_id,
                   GREATEST(0.0, LEAST(1.0, 1.0 - (m.embedding <=> $1::TEXT::VECTOR)))::FLOAT8 AS score
            FROM {qualified_table} m
            LEFT JOIN {qualified_agents} a ON a.id = m.agent_id
            WHERE m.embedding IS NOT NULL
              {scope_clause}
            ORDER BY m.embedding <=> $1::TEXT::VECTOR ASC, m.updated_at DESC
            LIMIT $3
            "
        )
    }

    async fn recall_impl(
        &self,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
        allowed_agent_ids: Option<Vec<String>>,
        category: Option<&str>,
        prompt_only: bool,
    ) -> Result<Vec<MemoryEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let query = normalize_recent_recall_query(query).trim().to_string();
        let recent_only = query.is_empty();
        let recall_settings = (self.recall_settings)();
        let mode = recall_settings.search_mode;
        let snapshot = self.vector.read().clone();
        let vector_live = !recent_only
            && self.vector_enabled
            && !matches!(mode, SearchMode::Bm25)
            && snapshot.ready
            && snapshot.embedder.dimensions() > 0;

        let mut query_literal: Option<String> = None;
        if vector_live {
            let embedding_text = crate::embeddings::query_embedding_text(
                recall_settings.query_prefix.as_deref(),
                &query,
            );
            match mode {
                SearchMode::Embedding => {
                    let embedding = snapshot.embedder.embed_one(&embedding_text).await?;
                    let literal = Self::embedding_literal_for_dimensions(
                        &embedding,
                        snapshot.embedder.dimensions(),
                    )?;
                    let still_current = {
                        let current = self.vector.read();
                        current.ready
                            && current.identity == snapshot.identity
                            && current.column_dimensions == snapshot.column_dimensions
                    };
                    if !still_current {
                        anyhow::bail!(
                            "embedding configuration changed while recall was in flight; retry the query"
                        );
                    }
                    query_literal = Some(literal);
                }
                SearchMode::Hybrid => match snapshot.embedder.embed_one(&embedding_text).await {
                    Ok(embedding) => {
                        match Self::embedding_literal_for_dimensions(
                            &embedding,
                            snapshot.embedder.dimensions(),
                        ) {
                            Ok(literal) => {
                                let still_current = {
                                    let current = self.vector.read();
                                    current.ready
                                        && current.identity == snapshot.identity
                                        && current.column_dimensions == snapshot.column_dimensions
                                };
                                if still_current {
                                    query_literal = Some(literal);
                                } else {
                                    ::zeroclaw_log::record!(
                                        WARN,
                                        ::zeroclaw_log::Event::new(
                                            module_path!(),
                                            ::zeroclaw_log::Action::Note
                                        )
                                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                                        "memory recall: embedding configuration changed during query embedding; using keyword results only"
                                    );
                                }
                            }
                            Err(error) => {
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Note
                                    )
                                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                    .with_attrs(::serde_json::json!({"error": format!("{error}")})),
                                    "memory recall: query embedding is invalid; using keyword results only"
                                );
                            }
                        }
                    }
                    Err(error) => {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": format!("{error}")})),
                            "memory recall: query embedding failed; using keyword results only"
                        );
                    }
                },
                SearchMode::Bm25 => {}
            }
        }

        let need_vector = vector_live && query_literal.is_some();
        let need_keyword = !(matches!(mode, SearchMode::Embedding) && vector_live);
        let candidate_limit = if need_keyword && need_vector {
            limit.saturating_mul(2)
        } else {
            limit
        };
        let mode_for_thread = mode;
        let vector_literal = query_literal;
        let expected_identity = snapshot.identity.clone();
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let qualified_meta = self.qualified_meta.clone();
        let table = self.table.clone();
        let sid = session_id.map(str::to_string);
        let since_owned = since.map(str::to_string);
        let until_owned = until.map(str::to_string);
        let allowed = allowed_agent_ids.unwrap_or_default();
        let category = category.map(str::to_string);
        let vector_weight = recall_settings.vector_weight;
        let keyword_weight = recall_settings.keyword_weight;

        run_on_os_thread(move || -> Result<Vec<MemoryEntry>> {
            let mut client = client.lock();
            let has_agent = !allowed.is_empty();
            let has_category = category.is_some();
            let mut next_placeholder = 4usize;
            let agent_placeholder = if has_agent {
                let placeholder = next_placeholder;
                next_placeholder += 1;
                Some(placeholder)
            } else {
                None
            };
            let category_placeholder = if has_category {
                let placeholder = next_placeholder;
                next_placeholder += 1;
                Some(placeholder)
            } else {
                None
            };
            let time_filter = recall_time_filter(
                since_owned.is_some(),
                until_owned.is_some(),
                next_placeholder,
            );
            let mut scope_clause =
                recall_scope_clause(agent_placeholder, category_placeholder, &time_filter);
            if prompt_only {
                scope_clause.push_str(&prompt_key_filter());
            }
            let keyword_sql = Self::build_keyword_recall_sql(
                &qualified_table,
                &qualified_agents,
                &scope_clause,
            );
            let limit_i64 = candidate_limit as i64;

            let (keyword_entries, vector_entries) = if need_vector {
                let literal = vector_literal
                    .as_deref()
                    .expect("need_vector requires a query embedding literal");
                let is_embedding_mode = matches!(mode_for_thread, SearchMode::Embedding);
                let mut tx = client
                    .build_transaction()
                    .isolation_level(IsolationLevel::RepeatableRead)
                    .read_only(true)
                    .start()?;
                let keyword_entries = if need_keyword {
                    Self::query_keyword_entries(
                        &mut tx,
                        &keyword_sql,
                        &query,
                        sid.as_deref(),
                        limit_i64,
                        &allowed,
                        category.as_deref(),
                        since_owned.as_deref(),
                        until_owned.as_deref(),
                    )?
                } else {
                    Vec::new()
                };
                let stored_identity =
                    match Self::stored_embedding_identity_on_transaction(
                        &mut tx,
                        &qualified_meta,
                        &table,
                    ) {
                        Ok(identity) => identity,
                        Err(error) => {
                            if is_embedding_mode {
                                return Err(error
                                    .context("PostgreSQL embedding identity lookup failed"));
                            }
                            ::zeroclaw_log::record!(
                                WARN,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Note
                                )
                                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                .with_attrs(::serde_json::json!({"error": format!("{error}")})),
                                "memory recall: embedding metadata unavailable; using keyword results only"
                            );
                            let mut entries = keyword_entries;
                            entries.truncate(limit);
                            return Ok(entries);
                        }
                    };
                let identity_matches = expected_identity
                    .as_ref()
                    .is_some_and(|expected| stored_identity.as_ref() == Some(expected));
                if !identity_matches {
                    if is_embedding_mode {
                        return Err(anyhow::Error::msg(
                            "PostgreSQL embedding identity changed; vector recall is disabled until the backend is refreshed",
                        ));
                    }
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(
                            module_path!(),
                            ::zeroclaw_log::Action::Note
                        )
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "stored_identity": stored_identity.map(|identity| identity.to_string()),
                            "expected_identity": expected_identity.as_ref().map(ToString::to_string),
                        })),
                        "memory recall: stored embedding identity does not match this handle; using keyword results only"
                    );
                    let mut entries = keyword_entries;
                    entries.truncate(limit);
                    return Ok(entries);
                }
                let vectors_stale = match Self::vectors_marked_stale_on_transaction(
                    &mut tx,
                    &qualified_meta,
                    &table,
                ) {
                    Ok(stale) => stale,
                    Err(error) => {
                        if is_embedding_mode {
                            return Err(
                                error.context("PostgreSQL embedding staleness lookup failed")
                            );
                        }
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": format!("{error}")})),
                            "memory recall: could not check embedding staleness; using keyword results only"
                        );
                        let mut entries = keyword_entries;
                        entries.truncate(limit);
                        return Ok(entries);
                    }
                };
                if vectors_stale {
                    if is_embedding_mode {
                        return Err(anyhow::Error::msg(
                            "PostgreSQL vectors are marked stale; run `zeroclaw memory reindex` after fixing embedding write access",
                        ));
                    }
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(
                            module_path!(),
                            ::zeroclaw_log::Action::Note
                        )
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                        "memory recall: table vectors are marked stale; using keyword results only"
                    );
                    let mut entries = keyword_entries;
                    entries.truncate(limit);
                    return Ok(entries);
                }
                let sql = Self::build_vector_recall_sql(
                    &qualified_table,
                    &qualified_agents,
                    &scope_clause,
                );
                let mut params: Vec<&(dyn ToSql + Sync)> = vec![&literal, &sid, &limit_i64];
                if has_agent {
                    params.push(&allowed);
                }
                if has_category {
                    params.push(&category);
                }
                if since_owned.is_some() {
                    params.push(&since_owned);
                }
                if until_owned.is_some() {
                    params.push(&until_owned);
                }
                let rows = match tx.query(&sql, &params) {
                    Ok(rows) => rows,
                    Err(error) => {
                        if is_embedding_mode {
                            return Err(anyhow::Error::from(error)
                                .context("PostgreSQL vector recall query failed"));
                        }
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": format!("{error}")})),
                            "memory recall: vector stage failed; using keyword results only"
                        );
                        let mut entries = keyword_entries;
                        entries.truncate(limit);
                        return Ok(entries);
                    }
                };
                let vector_entries = rows
                    .iter()
                    .map(Self::row_to_entry)
                    .collect::<Result<Vec<MemoryEntry>>>()?;
                tx.commit()?;
                (keyword_entries, vector_entries)
            } else {
                let keyword_entries = if need_keyword {
                    Self::query_keyword_entries(
                        &mut *client,
                        &keyword_sql,
                        &query,
                        sid.as_deref(),
                        limit_i64,
                        &allowed,
                        category.as_deref(),
                        since_owned.as_deref(),
                        until_owned.as_deref(),
                    )?
                } else {
                    Vec::new()
                };
                (keyword_entries, Vec::new())
            };

            if matches!(mode_for_thread, SearchMode::Embedding) && need_vector && !need_keyword {
                let mut entries = vector_entries;
                entries.truncate(limit);
                return Ok(entries);
            }

            if !need_vector || vector_entries.is_empty() {
                let mut entries = keyword_entries;
                entries.truncate(limit);
                return Ok(entries);
            }

            if !need_keyword || keyword_entries.is_empty() {
                let mut entries = vector_entries;
                entries.truncate(limit);
                return Ok(entries);
            }

            let vector_pairs: Vec<(String, f32)> = vector_entries
                .iter()
                .map(|entry| (entry.id.clone(), entry.score.unwrap_or(0.0) as f32))
                .collect();
            let keyword_pairs: Vec<(String, f32)> = keyword_entries
                .iter()
                .map(|entry| (entry.id.clone(), entry.score.unwrap_or(0.0) as f32))
                .collect();
            let merged = vector::hybrid_merge(
                &vector_pairs,
                &keyword_pairs,
                vector_weight,
                keyword_weight,
                limit,
            );
            let mut entries_by_id = std::collections::HashMap::new();
            for entry in keyword_entries.into_iter().chain(vector_entries) {
                entries_by_id.entry(entry.id.clone()).or_insert(entry);
            }
            let mut results = Vec::with_capacity(merged.len());
            for scored in merged {
                if let Some(mut entry) = entries_by_id.remove(&scored.id) {
                    entry.score = Some(f64::from(scored.final_score));
                    results.push(entry);
                }
            }
            Ok(results)
        })
        .await
    }
}

struct VectorInitContext {
    schema: String,
    table: String,
    schema_ident: String,
    qualified_table: String,
    qualified_meta: String,
    vector_enabled: bool,
    configured_dimensions: usize,
    embedder_dimensions: usize,
    identity: Option<EmbeddingIdentity>,
}

#[derive(Clone)]
struct VectorInitResult {
    ready: bool,
    column_dimensions: Option<usize>,
}

fn parse_embedding_column_type(declared_type: &str) -> EmbeddingColumnState {
    let trimmed = declared_type.trim();
    let unqualified = trimmed.rsplit('.').next().unwrap_or(trimmed).trim();
    let Some(rest) = unqualified.strip_prefix("vector") else {
        return EmbeddingColumnState::Unsupported(trimmed.to_string());
    };
    if rest.is_empty() {
        return EmbeddingColumnState::Unsupported(trimmed.to_string());
    }
    let Some(inner) = rest
        .strip_prefix('(')
        .and_then(|value| value.strip_suffix(')'))
    else {
        return EmbeddingColumnState::Unsupported(trimmed.to_string());
    };
    match inner.trim().parse::<usize>() {
        Ok(dimensions) if dimensions > 0 => EmbeddingColumnState::Vector(dimensions),
        _ => EmbeddingColumnState::Unsupported(trimmed.to_string()),
    }
}

async fn run_on_os_thread<F, T>(f: F) -> Result<T>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = oneshot::channel();

    std::thread::Builder::new()
        .name("postgres-memory-op".to_string())
        .spawn(move || {
            let result = f();
            let _ = tx.send(result);
        })
        .context("failed to spawn PostgreSQL operation thread")?;

    rx.await.map_err(|_| {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure),
            "PostgreSQL operation thread terminated unexpectedly"
        );
        anyhow::Error::msg("PostgreSQL operation thread terminated unexpectedly")
    })?
}

fn run_sync_on_os_thread<F, T>(f: F) -> Result<T>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    let handle = std::thread::Builder::new()
        .name("postgres-memory-sync".to_string())
        .spawn(f)
        .context("failed to spawn PostgreSQL operation thread")?;
    handle.join().map_err(|_| {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure),
            "PostgreSQL operation thread panicked"
        );
        anyhow::Error::msg("PostgreSQL operation thread panicked")
    })?
}

pub(super) fn validate_identifier(value: &str, field_name: &str) -> Result<()> {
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

pub(super) fn quote_identifier(value: &str) -> String {
    format!("\"{value}\"")
}

/// Match the autosave predicate before SQL LIMIT without LIKE's wildcard underscores.
fn prompt_key_filter() -> String {
    // Rust trim uses Unicode White_Space; btrim defaults to ASCII space.
    let whitespace: String = [
        9, 10, 11, 12, 13, 32, 133, 160, 5760, 8192, 8193, 8194, 8195, 8196, 8197, 8198, 8199,
        8200, 8201, 8202, 8232, 8233, 8239, 8287, 12288,
    ]
    .into_iter()
    .filter_map(char::from_u32)
    .collect();
    // ASCII-only case folding matches is_user_autosave_key in every DB locale.
    let key = format!(
        "translate(btrim(m.key, '{whitespace}'), 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz')"
    );
    format!(" AND {key} != 'user_msg' AND left({key}, 9) != 'user_msg_'")
}

fn recall_time_filter(since: bool, until: bool, first_placeholder: usize) -> String {
    // Bind the string bounds as text and let PostgreSQL parse the timestamps.
    match (since, until) {
        (true, true) => format!(
            " AND m.created_at >= ${first_placeholder}::TEXT::TIMESTAMPTZ AND m.created_at <= ${}::TEXT::TIMESTAMPTZ",
            first_placeholder + 1
        ),
        (true, false) => {
            format!(" AND m.created_at >= ${first_placeholder}::TEXT::TIMESTAMPTZ")
        }
        (false, true) => {
            format!(" AND m.created_at <= ${first_placeholder}::TEXT::TIMESTAMPTZ")
        }
        (false, false) => String::new(),
    }
}

fn recall_scope_clause(
    agent_placeholder: Option<usize>,
    category_placeholder: Option<usize>,
    time_filter: &str,
) -> String {
    let mut clause = String::from(" AND ($2::TEXT IS NULL OR m.session_id = $2)");
    if let Some(placeholder) = agent_placeholder {
        clause.push_str(&format!(" AND m.agent_id = ANY(${placeholder})"));
    }
    if let Some(placeholder) = category_placeholder {
        clause.push_str(&format!(" AND m.category = ${placeholder}"));
    }
    clause.push_str(time_filter);
    clause
}

#[async_trait]
impl Memory for PostgresMemory {
    fn name(&self) -> &str {
        "postgres"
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
        let embedder: Arc<dyn EmbeddingProvider> =
            Arc::from(zeroclaw_providers::embedding::create_embedding_provider(
                model_provider,
                api_key,
                model,
                dimensions,
            ));
        let identity = (embedder.dimensions() > 0).then(|| EmbeddingIdentity {
            provider: model_provider.to_string(),
            model: model.to_string(),
            dimensions: embedder.dimensions(),
        });
        self.swap_embedder(embedder, identity);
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
        self.recall_impl(query, limit, session_id, since, until, None, None, false)
            .await
    }

    async fn recall_for_prompt(
        &self,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        self.recall_impl(query, limit, session_id, None, None, None, None, true)
            .await
    }

    async fn recall_for_prompt_for_agents(
        &self,
        allowed_agent_ids: &[&str],
        query: &str,
        limit: usize,
        session_id: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        if allowed_agent_ids.is_empty() {
            return self.recall_for_prompt(query, limit, session_id).await;
        }

        let allowed: Vec<String> = allowed_agent_ids.iter().map(|s| (*s).to_string()).collect();
        self.recall_impl(
            query,
            limit,
            session_id,
            None,
            None,
            Some(allowed),
            None,
            true,
        )
        .await
    }

    async fn get(&self, key: &str) -> Result<Option<MemoryEntry>> {
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let key = key.to_string();

        run_on_os_thread(move || -> Result<Option<MemoryEntry>> {
            let mut client = client.lock();
            let stmt = format!(
                "
                SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, a.alias AS agent_alias, m.agent_id
                FROM {qualified_table} m
                LEFT JOIN {qualified_agents} a ON a.id = m.agent_id
                WHERE m.key = $1
                LIMIT 1
                "
            );

            let row = client.query_opt(&stmt, &[&key])?;
            row.as_ref().map(Self::row_to_entry).transpose()
        })
        .await
    }

    async fn get_for_agent(&self, key: &str, agent_id: &str) -> Result<Option<MemoryEntry>> {
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let key = key.to_string();
        let agent_id = agent_id.to_string();

        run_on_os_thread(move || -> Result<Option<MemoryEntry>> {
            let mut client = client.lock();
            let stmt = format!(
                "
                SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, a.alias AS agent_alias, m.agent_id
                FROM {qualified_table} m
                LEFT JOIN {qualified_agents} a ON a.id = m.agent_id
                WHERE m.key = $1 AND m.agent_id = $2
                LIMIT 1
                "
            );

            let row = client.query_opt(&stmt, &[&key, &agent_id])?;
            row.as_ref().map(Self::row_to_entry).transpose()
        })
        .await
    }

    async fn list(
        &self,
        category: Option<&MemoryCategory>,
        session_id: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let category = category.map(Self::category_to_str);
        let sid = session_id.map(str::to_string);

        run_on_os_thread(move || -> Result<Vec<MemoryEntry>> {
            let mut client = client.lock();
            let stmt = format!(
                "
                SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, a.alias AS agent_alias, m.agent_id
                FROM {qualified_table} m
                LEFT JOIN {qualified_agents} a ON a.id = m.agent_id
                WHERE ($1::TEXT IS NULL OR m.category = $1)
                  AND ($2::TEXT IS NULL OR m.session_id = $2)
                ORDER BY m.updated_at DESC
                "
            );

            let category_ref = category.as_deref();
            let session_ref = sid.as_deref();
            let rows = client.query(&stmt, &[&category_ref, &session_ref])?;
            rows.iter()
                .map(Self::row_to_entry)
                .collect::<Result<Vec<MemoryEntry>>>()
        })
        .await
    }

    async fn forget(&self, key: &str) -> Result<bool> {
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let key = key.to_string();

        run_on_os_thread(move || -> Result<bool> {
            let mut client = client.lock();
            let stmt = format!("DELETE FROM {qualified_table} WHERE key = $1");
            let deleted = client.execute(&stmt, &[&key])?;
            Ok(deleted > 0)
        })
        .await
    }

    async fn forget_for_agent(&self, key: &str, agent_id: &str) -> Result<bool> {
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let key = key.to_string();
        let agent_id = agent_id.to_string();

        run_on_os_thread(move || -> Result<bool> {
            let mut client = client.lock();
            let stmt = format!("DELETE FROM {qualified_table} WHERE key = $1 AND agent_id = $2");
            let deleted = client.execute(&stmt, &[&key, &agent_id])?;
            Ok(deleted > 0)
        })
        .await
    }

    async fn purge_session_for_agent(&self, session_id: &str, agent_id: &str) -> Result<usize> {
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let session_id = session_id.to_string();
        let agent_id = agent_id.to_string();

        run_on_os_thread(move || -> Result<usize> {
            let mut client = client.lock();
            let stmt =
                format!("DELETE FROM {qualified_table} WHERE session_id = $1 AND agent_id = $2");
            let deleted = client.execute(&stmt, &[&session_id, &agent_id])?;
            usize::try_from(deleted).context("PostgreSQL returned an oversized delete count")
        })
        .await
    }

    async fn purge_agent(&self, agent_alias: &str) -> Result<usize> {
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let alias = agent_alias.to_string();

        run_on_os_thread(move || -> Result<usize> {
            let mut client = client.lock();
            let stmt = format!(
                "DELETE FROM {qualified_table} WHERE agent_id = (SELECT id FROM {qualified_agents} WHERE alias = $1)"
            );
            let deleted = client.execute(&stmt, &[&alias])?;
            usize::try_from(deleted).context("PostgreSQL returned an oversized delete count")
        })
        .await
    }

    async fn export_agent(&self, agent_alias: &str) -> Result<Vec<MemoryEntry>> {
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let alias = agent_alias.to_string();

        run_on_os_thread(move || -> Result<Vec<MemoryEntry>> {
            let mut client = client.lock();
            let stmt = format!(
                "
                SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, a.alias AS agent_alias, m.agent_id
                FROM {qualified_table} m
                LEFT JOIN {qualified_agents} a ON a.id = m.agent_id
                WHERE m.agent_id = (SELECT id FROM {qualified_agents} WHERE alias = $1)
                ORDER BY m.created_at ASC
                "
            );
            let rows = client.query(&stmt, &[&alias])?;
            rows.iter()
                .map(Self::row_to_entry)
                .collect::<Result<Vec<MemoryEntry>>>()
        })
        .await
    }

    async fn rename_agent(&self, from: &str, to: &str) -> Result<usize> {
        let client = self.client.get().clone();
        let qualified_agents = self.qualified_agents.clone();
        let qualified_table = self.qualified_table.clone();
        let from = from.to_string();
        let to = to.to_string();

        run_on_os_thread(move || -> Result<usize> {
            let mut client = client.lock();
            let mut tx = client.transaction()?;
            let to_rows: i64 = tx
                .query_one(
                    &format!(
                        "SELECT COUNT(*) FROM {qualified_table} WHERE agent_id = (SELECT id FROM {qualified_agents} WHERE alias = $1)"
                    ),
                    &[&to],
                )?
                .get(0);
            if to_rows > 0 {
                anyhow::bail!(
                    "cannot rename agent memory to `{to}`: an existing memory store under that alias has {to_rows} row(s); refusing to merge"
                );
            }
            tx.execute(
                &format!("DELETE FROM {qualified_agents} WHERE alias = $1"),
                &[&to],
            )?;
            let updated = tx.execute(
                &format!("UPDATE {qualified_agents} SET alias = $2 WHERE alias = $1"),
                &[&from, &to],
            )?;
            tx.commit()?;
            usize::try_from(updated).context("PostgreSQL returned an oversized update count")
        })
        .await
    }

    async fn count_agent(&self, agent_alias: &str) -> Result<usize> {
        let client = self.client.get().clone();
        let qualified_agents = self.qualified_agents.clone();
        let alias = agent_alias.to_string();

        run_on_os_thread(move || -> Result<usize> {
            let mut client = client.lock();
            // Mirror `rename_agent`: it moves the `agents` row (alias -> id), so
            // residue is the presence of that alias row (0 or 1), NOT the memory-
            // row count (which would miss an agents-row-only lag).
            let stmt = format!("SELECT COUNT(*) FROM {qualified_agents} WHERE alias = $1");
            let row = client.query_one(&stmt, &[&alias])?;
            let count: i64 = row.get(0);
            usize::try_from(count).context("PostgreSQL returned an oversized agent count")
        })
        .await
    }

    async fn count(&self) -> Result<usize> {
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();

        run_on_os_thread(move || -> Result<usize> {
            let mut client = client.lock();
            let stmt = format!("SELECT COUNT(*) FROM {qualified_table}");
            let count: i64 = client.query_one(&stmt, &[])?.get(0);
            let count =
                usize::try_from(count).context("PostgreSQL returned a negative memory count")?;
            Ok(count)
        })
        .await
    }

    async fn health_check(&self) -> bool {
        let client = self.client.get().clone();
        run_on_os_thread(move || Ok(client.lock().simple_query("SELECT 1").is_ok()))
            .await
            .unwrap_or(false)
    }

    async fn store_with_agent(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        _namespace: Option<&str>,
        _importance: Option<f64>,
        agent_id: Option<&str>,
    ) -> Result<()> {
        // Compute the embedding before taking the client mutex so a slow
        // provider does not block other PostgreSQL operations.
        let snapshot = self.vector.read().clone();
        let computed_embedding = if snapshot.ready
            && snapshot.column_dimensions == Some(snapshot.embedder.dimensions())
        {
            match snapshot.embedder.embed_one(content).await {
                Ok(embedding) => Some(embedding),
                Err(error) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({
                                "key": key,
                                "error": format!("{error}"),
                            })),
                        "memory store: embedding failed; persisting row without a vector (run `zeroclaw memory reindex` to backfill once the embedder recovers)"
                    );
                    None
                }
            }
        } else {
            None
        };

        let current = self.vector.read().clone();
        let known_vector_column = current.column_dimensions.is_some();
        let include_embedding_column = self.vector_enabled && known_vector_column;
        let mut embedding_literal: Option<String> = None;
        if include_embedding_column && let Some(embedding) = computed_embedding {
            let still_compatible = current.ready
                && current.identity == snapshot.identity
                && current.column_dimensions == Some(embedding.len());
            if still_compatible {
                match Self::embedding_literal_for_dimensions(&embedding, embedding.len()) {
                    Ok(literal) => embedding_literal = Some(literal),
                    Err(error) => {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({
                                "key": key,
                                "error": format!("{error}"),
                            })),
                            "memory store: embedding is invalid; persisting row without a vector"
                        );
                    }
                }
            } else {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"key": key})),
                    "memory store: vector configuration changed while embedding; persisting row without a vector to avoid a stale embedding"
                );
            }
        }

        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let qualified_meta = self.qualified_meta.clone();
        let schema = self.schema.clone();
        let table = self.table.clone();
        let vector_enabled = self.vector_enabled;
        let expected_identity = snapshot.identity.clone();
        let key = key.to_string();
        let content = content.to_string();
        let category = Self::category_to_str(&category);
        let sid = session_id.map(str::to_string);
        let aid = agent_id.map(str::to_string);

        run_on_os_thread(move || -> Result<()> {
            let now = Utc::now();
            let mut client = client.lock();
            let id = Uuid::new_v4().to_string();
            let stmt_with_embedding = format!(
                "
                INSERT INTO {qualified_table}
                    (id, key, content, category, created_at, updated_at, session_id, agent_id, embedding)
                VALUES
                    ($1, $2, $3, $4, $5, $6, $7,
                     COALESCE($8, (SELECT id FROM {qualified_agents} WHERE alias = 'default' LIMIT 1)),
                     $9::TEXT::VECTOR)
                ON CONFLICT (agent_id, key) DO UPDATE SET
                    content = EXCLUDED.content,
                    category = EXCLUDED.category,
                    updated_at = EXCLUDED.updated_at,
                    session_id = EXCLUDED.session_id,
                    embedding = EXCLUDED.embedding
                "
            );
            let stmt_plain = format!(
                "
                INSERT INTO {qualified_table}
                    (id, key, content, category, created_at, updated_at, session_id, agent_id)
                VALUES
                    ($1, $2, $3, $4, $5, $6, $7,
                     COALESCE($8, (SELECT id FROM {qualified_agents} WHERE alias = 'default' LIMIT 1)))
                ON CONFLICT (agent_id, key) DO UPDATE SET
                    content = EXCLUDED.content,
                    category = EXCLUDED.category,
                    updated_at = EXCLUDED.updated_at,
                    session_id = EXCLUDED.session_id
                RETURNING (xmax <> 0) AS updated
                "
            );

            // Plain/fallback writer: content + old-vector invalidation happen in
            // one transaction. It also detects a column created after a
            // disabled handle opened, and never commits content before the
            // stale marker is written.
            let write_fallback = |client: &mut Client| -> Result<()> {
                let mut tx = client.transaction()?;
                Self::lock_identity_guard_tx(&mut tx, &qualified_meta, &table)?;
                let column_state =
                    Self::inspect_embedding_column_tx(&mut tx, &schema, &table)?;
                if column_state.is_vector() {
                    let embedding_write = {
                        let mut sp = tx.savepoint("zc_embedding_write")?;
                        match sp.execute(
                            &stmt_with_embedding,
                            &[
                                &id,
                                &key,
                                &content,
                                &category,
                                &now,
                                &now,
                                &sid,
                                &aid,
                                &None::<String>,
                            ],
                        ) {
                            Ok(_) => {
                                sp.commit()?;
                                Ok(())
                            }
                            Err(error) => {
                                drop(sp);
                                Err(error)
                            }
                        }
                    };
                    match embedding_write {
                        Ok(()) => {
                            tx.commit()?;
                            return Ok(());
                        }
                        Err(error) => {
                            ::zeroclaw_log::record!(
                                WARN,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Note
                                )
                                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                .with_attrs(::serde_json::json!({
                                    "key": key.as_str(),
                                    "error": format!("{error}"),
                                })),
                                "memory store: could not write the embedding column; falling back to plain row write without touching it"
                            );
                        }
                    }
                }
                let row_existed: bool = tx
                    .query_one(
                        &stmt_plain,
                        &[&id, &key, &content, &category, &now, &now, &sid, &aid],
                    )?
                    .get("updated");
                let could_retain_old_vector =
                    row_existed && (column_state.is_vector() || known_vector_column);
                let mut stale_marked = false;
                if column_state.is_vector() || vector_enabled || known_vector_column {
                    let marker_write = {
                        let mut sp = tx.savepoint("zc_vectors_stale")?;
                        match Self::mark_vectors_stale_tx(&mut sp, &qualified_meta, &table) {
                            Ok(()) => {
                                sp.commit()?;
                                Ok(())
                            }
                            Err(error) => {
                                drop(sp);
                                Err(error)
                            }
                        }
                    };
                    match marker_write {
                        Ok(()) => stale_marked = true,
                        Err(marker_error) => {
                            ::zeroclaw_log::record!(
                                WARN,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Note
                                )
                                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                .with_attrs(::serde_json::json!({
                                    "key": key.as_str(),
                                    "error": format!("{marker_error}"),
                                })),
                                "memory store: could not update the embedding column and could not mark table vectors stale"
                            );
                        }
                    }
                }
                if could_retain_old_vector && !stale_marked {
                    anyhow::bail!(
                        "cannot update memory key {:?}: old embedding could not be cleared and vectors could not be marked stale; fixing embedding write access or memory_meta availability is required",
                        key
                    );
                }
                tx.commit()?;
                Ok(())
            };

            if include_embedding_column
                && let Some(literal) = embedding_literal
            {
                let mut fallback = false;
                {
                    let mut tx = client.transaction()?;
                    let metadata = Self::lock_identity_guard_tx(&mut tx, &qualified_meta, &table)
                        .and_then(|()| {
                            Self::stored_embedding_identity_for_update_tx(
                                &mut tx,
                                &qualified_meta,
                                &table,
                            )
                        });
                    match metadata {
                        Ok(stored_identity) => {
                            let identity_matches = expected_identity.as_ref().is_some_and(
                                |expected| stored_identity.as_ref() == Some(expected),
                            );
                            let final_embedding = if identity_matches {
                                Some(literal)
                            } else {
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Note
                                    )
                                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                    .with_attrs(::serde_json::json!({
                                        "key": key.as_str(),
                                        "stored_identity": stored_identity.map(|identity| identity.to_string()),
                                        "expected_identity": expected_identity.as_ref().map(ToString::to_string),
                                    })),
                                    "memory store: embedding identity changed before the database write; persisting row without a vector"
                                );
                                None
                            };
                            match tx.execute(
                                &stmt_with_embedding,
                                &[
                                    &id,
                                    &key,
                                    &content,
                                    &category,
                                    &now,
                                    &now,
                                    &sid,
                                    &aid,
                                    &final_embedding,
                                ],
                            ) {
                                Ok(_) => tx.commit()?,
                                Err(error) => {
                                    ::zeroclaw_log::record!(
                                        WARN,
                                        ::zeroclaw_log::Event::new(
                                            module_path!(),
                                            ::zeroclaw_log::Action::Note
                                        )
                                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                        .with_attrs(::serde_json::json!({
                                            "key": key.as_str(),
                                            "error": format!("{error}"),
                                        })),
                                        "memory store: vector write failed; retrying row without a vector"
                                    );
                                    fallback = true;
                                }
                            }
                        }
                        Err(error) => {
                            ::zeroclaw_log::record!(
                                WARN,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Note
                                )
                                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                .with_attrs(::serde_json::json!({
                                    "key": key.as_str(),
                                    "error": format!("{error}"),
                                })),
                                "memory store: embedding metadata unavailable; persisting row without a vector"
                            );
                            fallback = true;
                        }
                    }
                }
                if fallback {
                    write_fallback(&mut client)?;
                }
            } else {
                write_fallback(&mut client)?;
            }
            Ok(())
        })
        .await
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
        // Empty allowlist means "no agent filter": fall back to plain
        // recall. The wrapper always includes the bound agent's UUID,
        // so a non-empty allowlist is the live-runtime case.
        if allowed_agent_ids.is_empty() {
            return self.recall(query, limit, session_id, since, until).await;
        }

        let allowed: Vec<String> = allowed_agent_ids.iter().map(|s| (*s).to_string()).collect();
        self.recall_impl(
            query,
            limit,
            session_id,
            since,
            until,
            Some(allowed),
            None,
            false,
        )
        .await
    }

    async fn ensure_agent_uuid(&self, alias: &str) -> Result<String> {
        let client = self.client.get().clone();
        let qualified_agents = self.qualified_agents.clone();
        let alias = alias.to_string();
        run_on_os_thread(move || -> Result<String> {
            let mut client = client.lock();
            let candidate = Uuid::new_v4().to_string();
            client.execute(
                &format!(
                    "INSERT INTO {qualified_agents} (id, alias, created_at)
                     VALUES ($1, $2, NOW())
                     ON CONFLICT (alias) DO NOTHING"
                ),
                &[&candidate, &alias],
            )?;
            let row: String = client
                .query_one(
                    &format!("SELECT id FROM {qualified_agents} WHERE alias = $1 LIMIT 1"),
                    &[&alias],
                )?
                .get(0);
            Ok(row)
        })
        .await
    }

    async fn reindex(&self) -> Result<usize> {
        let initial = self.vector.read().clone();
        if !self.vector_enabled || !initial.ready || initial.embedder.dimensions() == 0 {
            return Ok(0);
        }

        let stale_client = self.client.get().clone();
        let stale_table = self.table.clone();
        let stale_meta = self.qualified_meta.clone();
        let stale_qualified_table = self.qualified_table.clone();
        let stale_cleared = run_on_os_thread(move || -> Result<()> {
            let mut client = stale_client.lock();
            let mut tx = client.transaction()?;
            Self::lock_identity_guard_tx(&mut tx, &stale_meta, &stale_table)?;
            if !Self::vectors_marked_stale_tx(&mut tx, &stale_meta, &stale_table)? {
                tx.commit()?;
                return Ok(());
            }
            tx.execute(
                &format!(
                    "UPDATE {stale_qualified_table} SET embedding = NULL WHERE embedding IS NOT NULL"
                ),
                &[],
            )?;
            Self::clear_vectors_marked_stale_tx(&mut tx, &stale_meta, &stale_table)?;
            tx.commit()?;
            Ok(())
        })
        .await;
        if let Err(error) = stale_cleared {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": format!("{error}")})),
                "memory reindex: could not clear stale vectors; fix embedding write access or metadata availability and retry"
            );
            return Ok(0);
        }

        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let entries: Vec<(String, String)> =
            run_on_os_thread(move || -> Result<Vec<(String, String)>> {
                let mut client = client.lock();
                let stmt =
                    format!("SELECT id, content FROM {qualified_table} WHERE embedding IS NULL");
                let rows = client.query(&stmt, &[])?;
                Ok(rows
                    .iter()
                    .map(|row| (row.get::<_, String>(0), row.get::<_, String>(1)))
                    .collect())
            })
            .await?;

        let mut count = 0usize;
        for (id, content) in entries {
            let before = self.vector.read().clone();
            if !before.ready || before.embedder.dimensions() == 0 {
                break;
            }
            let expected_dimensions = before.embedder.dimensions();
            let embedding = match before.embedder.embed_one(&content).await {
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
            let literal = match Self::embedding_literal_for_dimensions(
                &embedding,
                expected_dimensions,
            ) {
                Ok(literal) => literal,
                Err(error) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({
                                "error_key": "memory.reindex_embedding_failed",
                                "memory_id": id,
                                "error": format!("{error}"),
                            })),
                        "memory reindex: embedding is invalid; leaving row without a vector for retry"
                    );
                    continue;
                }
            };
            let after = self.vector.read().clone();
            if !after.ready
                || after.identity != before.identity
                || after.embedder.dimensions() != expected_dimensions
            {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    "memory reindex: embedding configuration changed during backfill; stopping"
                );
                break;
            }
            let client = self.client.get().clone();
            let qualified_table = self.qualified_table.clone();
            let qualified_meta = self.qualified_meta.clone();
            let table = self.table.clone();
            let id_for_update = id.clone();
            let expected_identity = before.identity.clone();
            let updated = run_on_os_thread(move || -> Result<Option<u64>> {
                let mut client = client.lock();
                let mut tx = client.transaction()?;
                let metadata = Self::lock_identity_guard_tx(&mut tx, &qualified_meta, &table)
                    .and_then(|()| {
                        Self::stored_embedding_identity_for_update_tx(
                            &mut tx,
                            &qualified_meta,
                            &table,
                        )
                    });
                let stored_identity = match metadata {
                    Ok(identity) => identity,
                    Err(error) => {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({
                                "error_key": "memory.reindex_embedding_failed",
                                "error": format!("{error}"),
                            })),
                            "memory reindex: embedding metadata unavailable; stopping backfill"
                        );
                        return Ok(None);
                    }
                };
                if expected_identity.as_ref().is_none()
                    || stored_identity.as_ref() != expected_identity.as_ref()
                {
                    return Ok(None);
                }
                // Conditional update keeps the backfill race-safe: a concurrent
                // store that changed content or filled the vector wins.
                let stmt = format!(
                    "UPDATE {qualified_table} SET embedding = $1::TEXT::VECTOR
                     WHERE id = $2 AND content = $3 AND embedding IS NULL"
                );
                let updated = tx.execute(&stmt, &[&literal, &id_for_update, &content])?;
                tx.commit()?;
                Ok(Some(updated))
            })
            .await?;
            match updated {
                Some(updated) => count += usize::try_from(updated).unwrap_or(0),
                None => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                        "memory reindex: embedding identity changed or metadata became unavailable during backfill; stopping"
                    );
                    break;
                }
            }
        }
        Ok(count)
    }
}

impl ::zeroclaw_api::attribution::Attributable for PostgresMemory {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Memory(::zeroclaw_api::attribution::MemoryKind::Postgres)
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn postgres_test_url() -> String {
        std::env::var("ZEROCLAW_TEST_POSTGRES_URL")
            .expect("set ZEROCLAW_TEST_POSTGRES_URL to run ignored PostgreSQL tests")
    }

    #[test]
    fn recall_time_filter_qualifies_alias_and_preserves_placeholder_order() {
        let cases = [
            (false, false, 4, ""),
            (true, false, 4, " AND m.created_at >= $4::TEXT::TIMESTAMPTZ"),
            (false, true, 4, " AND m.created_at <= $4::TEXT::TIMESTAMPTZ"),
            (
                true,
                true,
                4,
                " AND m.created_at >= $4::TEXT::TIMESTAMPTZ AND m.created_at <= $5::TEXT::TIMESTAMPTZ",
            ),
            (false, false, 5, ""),
            (true, false, 5, " AND m.created_at >= $5::TEXT::TIMESTAMPTZ"),
            (false, true, 5, " AND m.created_at <= $5::TEXT::TIMESTAMPTZ"),
            (
                true,
                true,
                5,
                " AND m.created_at >= $5::TEXT::TIMESTAMPTZ AND m.created_at <= $6::TEXT::TIMESTAMPTZ",
            ),
        ];

        for (since, until, first_placeholder, expected) in cases {
            assert_eq!(
                recall_time_filter(since, until, first_placeholder),
                expected
            );
        }
    }

    #[test]
    fn valid_identifiers_pass_validation() {
        assert!(validate_identifier("public", "schema").is_ok());
        assert!(validate_identifier("_memories_01", "table").is_ok());
    }

    #[test]
    fn invalid_identifiers_are_rejected() {
        assert!(validate_identifier("", "schema").is_err());
        assert!(validate_identifier("1bad", "schema").is_err());
        assert!(validate_identifier("bad-name", "table").is_err());
    }

    #[test]
    fn parse_category_maps_known_and_custom_values() {
        assert_eq!(PostgresMemory::parse_category("core"), MemoryCategory::Core);
        assert_eq!(
            PostgresMemory::parse_category("daily"),
            MemoryCategory::Daily
        );
        assert_eq!(
            PostgresMemory::parse_category("conversation"),
            MemoryCategory::Conversation
        );
        assert_eq!(
            PostgresMemory::parse_category("custom_notes"),
            MemoryCategory::Custom("custom_notes".into())
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn drop_on_thread_drops_value_on_plain_os_thread() {
        let (tx, rx) = oneshot::channel::<bool>();

        struct DropGuard(Option<oneshot::Sender<bool>>);
        impl Drop for DropGuard {
            fn drop(&mut self) {
                // true  → dropped on a plain OS thread (no active Tokio runtime) ✓
                // false → dropped on a Tokio runtime thread ✗
                let on_plain_thread = tokio::runtime::Handle::try_current().is_err();
                let _ = self.0.take().unwrap().send(on_plain_thread);
            }
        }

        // Drop DropOnThread from inside the Tokio runtime — this is the
        // scenario that caused the nested-runtime panic in production.
        drop(DropOnThread::new(DropGuard(Some(tx))));

        let on_plain_thread = rx.await.expect("DropGuard did not fire");
        assert!(
            on_plain_thread,
            "DropOnThread must run Drop on a plain OS thread, not a Tokio runtime thread"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn new_does_not_panic_inside_tokio_runtime() {
        let outcome = std::panic::catch_unwind(|| {
            PostgresMemory::new(
                "test",
                "postgres://zeroclaw:password@127.0.0.1:1/zeroclaw",
                "public",
                "memories",
                Some(1),
                None,
                None,
            )
        });

        assert!(outcome.is_ok(), "PostgresMemory::new should not panic");
        assert!(
            outcome.unwrap().is_err(),
            "PostgresMemory::new should return a connect error for an unreachable endpoint"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn new_with_pgvector_enabled_does_not_panic_inside_tokio_runtime() {
        let outcome = std::panic::catch_unwind(|| {
            PostgresMemory::new(
                "test",
                "postgres://zeroclaw:password@127.0.0.1:1/zeroclaw",
                "public",
                "memories",
                Some(1),
                Some(true),
                Some(4),
            )
        });

        assert!(
            outcome.is_ok(),
            "PostgresMemory::new should not panic with pgvector enabled"
        );
        assert!(
            outcome.unwrap().is_err(),
            "PostgresMemory::new should return a connect error for an unreachable endpoint"
        );
    }

    struct TestSchema {
        admin: Client,
        name: String,
    }

    impl TestSchema {
        fn create(database_url: &str, purpose: &str) -> Self {
            let name = format!("zc_mem_{purpose}_{}", std::process::id());
            let mut admin = Client::connect(database_url, NoTls).unwrap();
            admin
                .batch_execute(&format!(
                    "DROP SCHEMA IF EXISTS {0} CASCADE; CREATE SCHEMA {0}",
                    quote_identifier(&name)
                ))
                .unwrap();
            Self { admin, name }
        }
    }

    impl Drop for TestSchema {
        fn drop(&mut self) {
            let _ = self.admin.batch_execute(&format!(
                "DROP SCHEMA IF EXISTS {} CASCADE",
                quote_identifier(&self.name)
            ));
        }
    }

    /// Live regression for the nested-runtime panic in the pgvector-enabled
    /// construction path: `try_enable_pgvector` must run inside the
    /// `postgres-memory-init` OS thread, because the synchronous postgres
    /// client calls `block_on` internally and panics on a Tokio runtime
    /// thread. The pgvector extension does not need to be installed in the
    /// target database — an unavailable extension takes the graceful
    /// keyword-only fallback, while the pre-fix code panics before that
    /// fallback is reached.
    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_new_with_pgvector_enabled_from_tokio_runtime_does_not_panic() {
        let database_url = std::env::var("ZEROCLAW_TEST_POSTGRES_URL")
            .expect("set ZEROCLAW_TEST_POSTGRES_URL to run ignored PostgreSQL tests");
        let schema = TestSchema::create(&database_url, "vec");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let memory = runtime.block_on(async {
            PostgresMemory::new(
                "test",
                &database_url,
                &schema.name,
                "memories",
                Some(5),
                Some(true),
                Some(4),
            )
        });

        let memory =
            memory.expect("pgvector-enabled construction from a Tokio runtime should succeed");
        drop(memory);
        drop(runtime);
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_backend_round_trip_uses_isolated_schema() {
        let database_url = postgres_test_url();
        let schema = TestSchema::create(&database_url, "round_trip");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            let reopen = || {
                PostgresMemory::new(
                    "ci",
                    &database_url,
                    &schema.name,
                    "memories",
                    Some(5),
                    Some(false),
                    None,
                )
                .expect("open PostgreSQL memory backend")
            };
            let memory = reopen();

            memory
                .store(
                    "ci_key",
                    "PostgreSQL CI value",
                    MemoryCategory::Core,
                    Some("ci_session"),
                )
                .await
                .unwrap();
            drop(memory);
            let memory = reopen();
            let stored = memory.get("ci_key").await.unwrap().unwrap();
            assert_eq!(stored.content, "PostgreSQL CI value");
            assert_eq!(stored.category, MemoryCategory::Core);
            assert_eq!(stored.session_id.as_deref(), Some("ci_session"));
            assert_eq!(memory.count().await.unwrap(), 1);
            assert!(memory.health_check().await);

            assert!(memory.upserts_by_owner_and_key());
            let memory = crate::ScannedMemory::new(
                memory,
                &zeroclaw_config::schema::MemoryPolicyConfig {
                    max_entries_per_category: 1,
                    max_entries_per_namespace: 1,
                    ..Default::default()
                },
            );
            memory
                .store(
                    "ci_key",
                    "PostgreSQL CI updated value",
                    MemoryCategory::Core,
                    Some("ci_session"),
                )
                .await
                .unwrap();
            drop(memory);
            let memory = reopen();
            let stored = memory.get("ci_key").await.unwrap().unwrap();
            assert_eq!(stored.content, "PostgreSQL CI updated value");
            assert_eq!(stored.category, MemoryCategory::Core);
            assert_eq!(stored.session_id.as_deref(), Some("ci_session"));
            assert_eq!(memory.count().await.unwrap(), 1);

            let entries = memory
                .list(Some(&MemoryCategory::Core), Some("ci_session"))
                .await
                .unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].content, "PostgreSQL CI updated value");
            assert!(
                memory
                    .list(Some(&MemoryCategory::Core), Some("ci_other_session"))
                    .await
                    .unwrap()
                    .is_empty()
            );

            let sibling_id = memory.ensure_agent_uuid("sibling").await.unwrap();
            memory
                .store_with_agent(
                    "ci_key",
                    "Sibling agent value",
                    MemoryCategory::Core,
                    Some("ci_session"),
                    None,
                    None,
                    Some(&sibling_id),
                )
                .await
                .unwrap();
            assert_eq!(memory.count().await.unwrap(), 2);
            let default_id = memory.ensure_agent_uuid("default").await.unwrap();
            assert!(
                memory
                    .forget_for_agent("ci_key", &default_id)
                    .await
                    .unwrap()
            );
            assert_eq!(memory.count().await.unwrap(), 1);
            let sibling_row = memory
                .get_for_agent("ci_key", &sibling_id)
                .await
                .unwrap()
                .expect("scoped deletion must preserve the sibling row");
            assert_eq!(sibling_row.content, "Sibling agent value");
            memory
                .store("ci_key", "Default again", MemoryCategory::Core, None)
                .await
                .unwrap();
            assert!(memory.forget("ci_key").await.unwrap());
            drop(memory);
            let memory = reopen();
            assert!(memory.get("ci_key").await.unwrap().is_none());
            assert_eq!(memory.count().await.unwrap(), 0);
            assert!(!memory.forget("ci_key").await.unwrap());
        });
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_prompt_key_filter_matches_rust_predicate() {
        let mut client = Client::connect(&postgres_test_url(), NoTls).unwrap();
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM (SELECT $1::TEXT AS key) m WHERE TRUE{})",
            prompt_key_filter()
        );
        for key in [
            "user_msg",
            "user_msg_",
            "USER_MSG_abc",
            "\tuser_msg_abc\n",
            "\u{2003}USER_MSG_abc\u{a0}",
            "userXmsg_abc",
            "user_message",
            "fact",
            "assistant_resp_abc",
            "üser_msg_abc",
        ] {
            let included: bool = client.query_one(&sql, &[&key]).unwrap().get(0);
            assert_eq!(included, !crate::is_user_autosave_key(key), "{key:?}");
        }
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_recall_accepts_text_date_bounds() {
        let database_url = postgres_test_url();
        let mut schema = TestSchema::create(&database_url, "recall_dates");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let memory = PostgresMemory::new(
            "ci",
            &database_url,
            &schema.name,
            "memories",
            Some(5),
            Some(false),
            None,
        )
        .unwrap();
        let default_id = runtime
            .block_on(memory.ensure_agent_uuid("default"))
            .unwrap();
        let sibling_id = runtime
            .block_on(memory.ensure_agent_uuid("sibling"))
            .unwrap();

        for (key, day, agent_id) in [
            ("before", 1, &default_id),
            ("inside", 2, &default_id),
            ("after", 3, &default_id),
            ("sibling", 2, &sibling_id),
        ] {
            let stamp = Utc.with_ymd_and_hms(2026, 1, day, 12, 0, 0).unwrap();
            schema
                .admin
                .execute(
                    &format!(
                        "INSERT INTO {} (id, key, content, category, created_at, updated_at, agent_id)
                         VALUES ($1, $1, 'fixture', 'core', $2, $2, $3)",
                        memory.qualified_table
                    ),
                    &[&key, &stamp, agent_id],
                )
                .unwrap();
        }

        let boundary = Some("2026-01-02T07:00:00-05:00");
        let keys = |entries: Vec<MemoryEntry>| {
            let mut keys: Vec<_> = entries.into_iter().map(|entry| entry.key).collect();
            keys.sort_unstable();
            keys
        };
        for (since, until, unscoped, scoped) in [
            (
                None,
                None,
                &["after", "before", "inside", "sibling"][..],
                &["after", "before", "inside"][..],
            ),
            (
                boundary,
                None,
                &["after", "inside", "sibling"][..],
                &["after", "inside"][..],
            ),
            (
                None,
                boundary,
                &["before", "inside", "sibling"][..],
                &["before", "inside"][..],
            ),
            (
                boundary,
                boundary,
                &["inside", "sibling"][..],
                &["inside"][..],
            ),
        ] {
            let entries = runtime
                .block_on(memory.recall("fixture", 10, None, since, until))
                .unwrap();
            assert_eq!(keys(entries), unscoped);
            let entries = runtime
                .block_on(memory.recall_for_agents(
                    &[&default_id],
                    "fixture",
                    10,
                    None,
                    since,
                    until,
                ))
                .unwrap();
            assert_eq!(keys(entries), scoped);
        }
    }

    #[test]
    fn rewrites_only_values_that_change_under_sanitization() {
        let distinct = vec![
            "slack_C123_1.2_user one".to_string(),
            "already_sanitized".to_string(),
            "whatsapp_123@g.us_alice".to_string(),
            "abc-DEF_123".to_string(),
        ];

        let rewrites = PostgresMemory::compute_session_id_rewrites(&distinct);
        assert_eq!(rewrites.len(), 2, "only the two raw forms need rewriting");

        let by_old: std::collections::HashMap<_, _> = rewrites.into_iter().collect();
        assert_eq!(
            by_old.get("slack_C123_1.2_user one").map(String::as_str),
            Some("slack_C123_1_2_user_one")
        );
        assert_eq!(
            by_old.get("whatsapp_123@g.us_alice").map(String::as_str),
            Some("whatsapp_123_g_us_alice")
        );
    }

    #[test]
    fn no_rewrites_when_all_values_already_sanitized() {
        let distinct = vec![
            "slack_C123_1_2_user_one".to_string(),
            "abc-DEF_123".to_string(),
            "".to_string(),
        ];
        let rewrites = PostgresMemory::compute_session_id_rewrites(&distinct);
        assert!(
            rewrites.is_empty(),
            "no UPDATE should be issued when every value is already sanitized"
        );
    }

    #[test]
    fn rewrite_plan_is_idempotent_when_reapplied() {
        let raw = "slack_C123_1.2_user one";
        let sanitized = sanitize_session_key(raw);

        let first = PostgresMemory::compute_session_id_rewrites(&[raw.to_string()]);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].1, sanitized);

        let second = PostgresMemory::compute_session_id_rewrites(&[sanitized]);
        assert!(
            second.is_empty(),
            "re-running the plan over the rewritten value yields no further rewrite"
        );
    }

    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    type TestHook = Box<dyn Fn() + Send + Sync>;

    #[derive(Clone)]
    struct TestEmbedding {
        dims: usize,
        calls: Arc<AtomicUsize>,
        fail: Arc<AtomicBool>,
        hook: Arc<parking_lot::Mutex<Option<TestHook>>>,
    }

    impl TestEmbedding {
        fn new(dims: usize) -> Self {
            Self {
                dims,
                calls: Arc::new(AtomicUsize::new(0)),
                fail: Arc::new(AtomicBool::new(false)),
                hook: Arc::new(parking_lot::Mutex::new(None)),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn set_failing(&self, failing: bool) {
            self.fail.store(failing, Ordering::SeqCst);
        }

        fn set_hook(&self, hook: impl Fn() + Send + Sync + 'static) {
            *self.hook.lock() = Some(Box::new(hook));
        }
    }

    #[async_trait::async_trait]
    impl EmbeddingProvider for TestEmbedding {
        fn name(&self) -> &str {
            "test"
        }

        fn dimensions(&self) -> usize {
            self.dims
        }

        async fn embed(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(hook) = self.hook.lock().as_ref() {
                hook();
            }
            if self.fail.load(Ordering::SeqCst) {
                anyhow::bail!("test embedding provider unavailable");
            }
            Ok(texts
                .iter()
                .map(|text| concept_vector(text, self.dims))
                .collect())
        }
    }

    fn concept_vector(text: &str, dims: usize) -> Vec<f32> {
        let text = text.to_lowercase();
        let axis = if text.contains("favourite color")
            || text.contains("favourite colour")
            || text.contains("favorite color")
            || text.contains("teal")
        {
            0
        } else if text.contains("facts") || text.contains("needle") {
            2
        } else if text.contains("whale") || text.contains("banana") {
            1
        } else {
            3
        };
        let len = dims.max(1);
        let mut vector = vec![0.0_f32; len];
        vector[axis % len] = 1.0;
        vector
    }

    #[derive(Clone)]
    struct MapEmbedding {
        dims: usize,
        vectors: std::collections::HashMap<&'static str, Vec<f32>>,
    }

    impl MapEmbedding {
        fn new(dims: usize, entries: impl IntoIterator<Item = (&'static str, Vec<f32>)>) -> Self {
            Self {
                dims,
                vectors: entries.into_iter().collect(),
            }
        }
    }

    #[async_trait::async_trait]
    impl EmbeddingProvider for MapEmbedding {
        fn name(&self) -> &str {
            "test-map"
        }

        fn dimensions(&self) -> usize {
            self.dims
        }

        async fn embed(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
            Ok(texts
                .iter()
                .map(|text| {
                    self.vectors
                        .get(text)
                        .cloned()
                        .unwrap_or_else(|| concept_vector(text, self.dims))
                })
                .collect())
        }
    }

    fn test_identity(model: &str, dimensions: usize) -> EmbeddingIdentity {
        EmbeddingIdentity {
            provider: "test".to_string(),
            model: model.to_string(),
            dimensions,
        }
    }

    fn new_vector_memory_on_table(
        database_url: &str,
        schema: &TestSchema,
        table: &str,
        dimensions: usize,
        search_mode: SearchMode,
        embedder: Arc<dyn EmbeddingProvider>,
        identity: Option<EmbeddingIdentity>,
        vector_enabled: bool,
    ) -> PostgresMemory {
        PostgresMemory::new_with_options(
            "ci",
            database_url,
            &schema.name,
            table,
            Some(5),
            PostgresVectorOptions {
                enabled: vector_enabled,
                dimensions,
                recall_settings: static_recall_settings(PostgresRecallSettings {
                    search_mode,
                    vector_weight: 0.7,
                    keyword_weight: 0.3,
                    query_prefix: None,
                }),
                embedder,
                identity,
            },
        )
        .expect("open PostgreSQL memory backend")
    }

    fn new_vector_memory(
        database_url: &str,
        schema: &TestSchema,
        dimensions: usize,
        search_mode: SearchMode,
        embedder: Arc<dyn EmbeddingProvider>,
        identity: Option<EmbeddingIdentity>,
        vector_enabled: bool,
    ) -> PostgresMemory {
        new_vector_memory_on_table(
            database_url,
            schema,
            "memories",
            dimensions,
            search_mode,
            embedder,
            identity,
            vector_enabled,
        )
    }

    fn vector_test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    }

    fn embedding_is_null(schema: &mut TestSchema, qualified_table: &str, key: &str) -> bool {
        schema
            .admin
            .query_one(
                &format!("SELECT embedding IS NULL FROM {qualified_table} WHERE key = $1"),
                &[&key],
            )
            .unwrap()
            .get(0)
    }

    fn table_index_names(schema: &mut TestSchema, table: &str) -> Vec<String> {
        schema
            .admin
            .query(
                "SELECT indexname::text
                 FROM pg_indexes
                 WHERE schemaname = $1 AND tablename = $2
                 ORDER BY indexname",
                &[&schema.name, &table],
            )
            .unwrap()
            .into_iter()
            .map(|row| row.get(0))
            .collect()
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_vector_only_recall_uses_pgvector_cosine_similarity() {
        let database_url = postgres_test_url();
        let mut schema = TestSchema::create(&database_url, "vec_only");
        let runtime = vector_test_runtime();
        let embedder = TestEmbedding::new(4);
        let memory = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Hybrid,
            Arc::new(embedder.clone()),
            Some(test_identity("model-a", 4)),
            true,
        );

        assert!(
            memory.vector_ready(),
            "pgvector must be usable in the PostgreSQL CI image"
        );
        let extension_installed: bool = schema
            .admin
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM pg_extension WHERE extname = 'vector')",
                &[],
            )
            .unwrap()
            .get(0);
        assert!(
            extension_installed,
            "vector acceptance tests require a pgvector-capable PostgreSQL image"
        );

        runtime.block_on(async {
            memory
                .store("teal_key", "teal paint", MemoryCategory::Core, None)
                .await
                .unwrap();
            let hits = memory
                .recall("favourite color", 10, None, None, None)
                .await
                .unwrap();
            assert_eq!(
                hits.first().map(|entry| entry.key.as_str()),
                Some("teal_key"),
                "a vector-only match whose keywords do not overlap must be recalled"
            );
            assert!(hits[0].score.unwrap() > 0.99);
        });
        assert!(!embedding_is_null(
            &mut schema,
            &memory.qualified_table,
            "teal_key"
        ));
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_hybrid_recall_handles_keyword_vector_and_both_matches() {
        let database_url = postgres_test_url();
        let schema = TestSchema::create(&database_url, "hybrid_modes");
        let runtime = vector_test_runtime();
        let query = vec![1.0_f32, 0.0, 0.0, 0.0];
        let keyword_row = vec![0.5_f32, 0.866_025_4, 0.0, 0.0];
        let vector_row = vec![0.6_f32, 0.8, 0.0, 0.0];
        let embedder = MapEmbedding::new(
            4,
            vec![
                ("alpha", query.clone()),
                ("alpha gamma?", query.clone()),
                ("favourite color", query),
                ("alpha keyword", keyword_row.clone()),
                ("alpha gamma", keyword_row),
                ("beta vector", vector_row),
                ("teal paint", vec![1.0_f32, 0.0, 0.0, 0.0]),
            ],
        );
        let memory = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Hybrid,
            Arc::new(embedder),
            Some(test_identity("model-a", 4)),
            true,
        );

        runtime.block_on(async {
            memory
                .store("kw", "alpha keyword", MemoryCategory::Core, Some("kw"))
                .await
                .unwrap();
            memory
                .store(
                    "kw_vec_comp",
                    "beta vector",
                    MemoryCategory::Core,
                    Some("kw"),
                )
                .await
                .unwrap();
            memory
                .store("vec", "teal paint", MemoryCategory::Core, Some("vec"))
                .await
                .unwrap();
            memory
                .store("both", "alpha gamma", MemoryCategory::Core, Some("both"))
                .await
                .unwrap();
            memory
                .store(
                    "both_vec_comp",
                    "beta vector",
                    MemoryCategory::Core,
                    Some("both"),
                )
                .await
                .unwrap();

            // Keyword matches "alpha keyword" while the competing vector row
            // has a higher cosine score. Only the keyword contribution moves
            // "kw" into first place after hybrid_merge.
            let kw_hits = memory
                .recall("alpha", 10, Some("kw"), None, None)
                .await
                .unwrap();
            assert_eq!(
                kw_hits
                    .iter()
                    .map(|entry| entry.key.as_str())
                    .collect::<Vec<_>>(),
                vec!["kw", "kw_vec_comp"]
            );

            // Vector only; no keyword overlap.
            let vec_hits = memory
                .recall("favourite color", 10, Some("vec"), None, None)
                .await
                .unwrap();
            assert_eq!(
                vec_hits.first().map(|entry| entry.key.as_str()),
                Some("vec")
            );

            // Both stages match "both"; its lower cosine score is lifted above
            // the vector-only competitor by the keyword score.
            let both_hits = memory
                .recall("alpha gamma?", 10, Some("both"), None, None)
                .await
                .unwrap();
            assert_eq!(
                both_hits
                    .iter()
                    .map(|entry| entry.key.as_str())
                    .collect::<Vec<_>>(),
                vec!["both", "both_vec_comp"]
            );
        });
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_empty_query_skips_embedding_and_returns_recent_entries() {
        let database_url = postgres_test_url();
        let schema = TestSchema::create(&database_url, "recent_skip");
        let runtime = vector_test_runtime();
        let embedder = TestEmbedding::new(4);
        let memory = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Hybrid,
            Arc::new(embedder.clone()),
            Some(test_identity("model-a", 4)),
            true,
        );

        runtime.block_on(async {
            memory
                .store("recent", "teal paint", MemoryCategory::Core, None)
                .await
                .unwrap();
            let calls_after_store = embedder.calls();
            let empty = memory.recall("", 5, None, None, None).await.unwrap();
            let wildcard = memory.recall("*", 5, None, None, None).await.unwrap();
            assert_eq!(empty.len(), 1);
            assert_eq!(wildcard.len(), 1);
            assert_eq!(
                embedder.calls(),
                calls_after_store,
                "empty and `*` recall must not call the embedding provider"
            );
        });
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_embedding_mode_does_not_return_keyword_only_rows() {
        let database_url = postgres_test_url();
        let schema = TestSchema::create(&database_url, "embedding_mode");
        let runtime = vector_test_runtime();
        let embedder = TestEmbedding::new(4);
        let identity = Some(test_identity("model-a", 4));
        let hybrid = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Hybrid,
            Arc::new(embedder.clone()),
            identity.clone(),
            true,
        );
        runtime.block_on(async {
            embedder.set_failing(true);
            hybrid
                .store(
                    "null_vector",
                    "needle in haystack",
                    MemoryCategory::Core,
                    None,
                )
                .await
                .unwrap();
            embedder.set_failing(false);
            hybrid
                .store("with_vector", "teal paint", MemoryCategory::Core, None)
                .await
                .unwrap();
            let hits = hybrid.recall("needle", 10, None, None, None).await.unwrap();
            assert!(
                hits.iter().any(|entry| entry.key == "null_vector"),
                "hybrid keyword-only matches must still work"
            );
        });
        drop(hybrid);

        let embedding_only = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Embedding,
            Arc::new(embedder),
            identity,
            true,
        );
        runtime.block_on(async {
            let hits = embedding_only
                .recall("needle", 10, None, None, None)
                .await
                .unwrap();
            assert!(
                hits.iter().all(|entry| entry.key != "null_vector"),
                "embedding mode must not return rows without vectors via keyword fallback: {hits:?}"
            );
        });
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_store_and_recall_handle_embedding_failures() {
        let database_url = postgres_test_url();
        let mut schema = TestSchema::create(&database_url, "embed_fail");
        let runtime = vector_test_runtime();
        let embedder = TestEmbedding::new(4);
        let identity = Some(test_identity("model-a", 4));
        let hybrid = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Hybrid,
            Arc::new(embedder.clone()),
            identity.clone(),
            true,
        );

        runtime.block_on(async {
            hybrid
                .store("k", "teal old content", MemoryCategory::Core, None)
                .await
                .unwrap();
        });
        assert!(!embedding_is_null(
            &mut schema,
            &hybrid.qualified_table,
            "k"
        ));

        embedder.set_failing(true);
        runtime.block_on(async {
            hybrid
                .store("k", "updated content", MemoryCategory::Core, None)
                .await
                .unwrap();
        });
        assert!(
            embedding_is_null(&mut schema, &hybrid.qualified_table, "k"),
            "a failed re-embed must clear the stale vector while storing the row"
        );
        runtime.block_on(async {
            let keyword_hits = hybrid.recall("updated", 5, None, None, None).await.unwrap();
            assert_eq!(keyword_hits.len(), 1);
            assert_eq!(keyword_hits[0].key, "k");
        });
        drop(hybrid);

        let embedding_only = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Embedding,
            Arc::new(embedder),
            identity,
            true,
        );
        runtime.block_on(async {
            let error = embedding_only
                .recall("updated", 5, None, None, None)
                .await
                .expect_err("embedding mode must propagate provider failures");
            assert!(
                error
                    .to_string()
                    .contains("test embedding provider unavailable")
            );
        });
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_vector_enabled_false_leaves_schema_and_keyword_recall_unchanged() {
        let database_url = postgres_test_url();
        let mut schema = TestSchema::create(&database_url, "vec_disabled");
        let runtime = vector_test_runtime();
        let embedder = TestEmbedding::new(4);
        let memory = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Hybrid,
            Arc::new(embedder.clone()),
            None,
            false,
        );

        runtime.block_on(async {
            memory
                .store("k", "keyword value", MemoryCategory::Core, None)
                .await
                .unwrap();
            let hits = memory.recall("keyword", 5, None, None, None).await.unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(
                embedder.calls(),
                0,
                "vector_enabled=false must not call the embedding provider"
            );
        });

        let embedding_column_exists: bool = schema
            .admin
            .query_one(
                "SELECT EXISTS(
                    SELECT 1 FROM pg_attribute a
                    JOIN pg_class c ON c.oid = a.attrelid
                    JOIN pg_namespace n ON n.oid = c.relnamespace
                    WHERE n.nspname = $1 AND c.relname = 'memories' AND a.attname = 'embedding'
                )",
                &[&schema.name],
            )
            .unwrap()
            .get(0);
        assert!(!embedding_column_exists);
        let meta_table_exists: bool = schema
            .admin
            .query_one(
                "SELECT to_regclass($1) IS NOT NULL",
                &[&format!("{}.memory_meta", schema.name)],
            )
            .unwrap()
            .get(0);
        assert!(!meta_table_exists);
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_vector_column_dimension_mismatch_falls_back_to_keyword_only() {
        let database_url = postgres_test_url();
        let mut schema = TestSchema::create(&database_url, "vec_mismatch");
        schema
            .admin
            .batch_execute("CREATE EXTENSION IF NOT EXISTS vector")
            .unwrap();
        schema
            .admin
            .batch_execute(&format!(
                "CREATE TABLE {}.memories (
                    id TEXT PRIMARY KEY,
                    key TEXT NOT NULL,
                    content TEXT NOT NULL,
                    category TEXT NOT NULL,
                    created_at TIMESTAMPTZ NOT NULL,
                    updated_at TIMESTAMPTZ NOT NULL,
                    session_id TEXT,
                    embedding vector(2)
                )",
                quote_identifier(&schema.name)
            ))
            .unwrap();
        let runtime = vector_test_runtime();
        let embedder = TestEmbedding::new(4);
        let memory = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Hybrid,
            Arc::new(embedder),
            Some(test_identity("model-a", 4)),
            true,
        );

        assert!(
            !memory.vector_ready(),
            "mismatched embedding column dimensions must disable the vector stage"
        );
        runtime.block_on(async {
            memory
                .store("k", "fallback keyword", MemoryCategory::Core, None)
                .await
                .unwrap();
            let hits = memory
                .recall("fallback", 5, None, None, None)
                .await
                .unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].key, "k");
        });
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_vector_scoping_preserves_session_agent_category_and_time_filters() {
        let database_url = postgres_test_url();
        let mut schema = TestSchema::create(&database_url, "vec_scope");
        let runtime = vector_test_runtime();
        let embedder = TestEmbedding::new(4);
        let memory = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Embedding,
            Arc::new(embedder),
            Some(test_identity("model-a", 4)),
            true,
        );

        let (default_id, sibling_id) = runtime.block_on(async {
            let default_id = memory.ensure_agent_uuid("default").await.unwrap();
            let sibling_id = memory.ensure_agent_uuid("sibling").await.unwrap();
            memory
                .store("a", "teal one", MemoryCategory::Core, Some("s1"))
                .await
                .unwrap();
            memory
                .store("b", "teal two", MemoryCategory::Core, Some("s2"))
                .await
                .unwrap();
            memory
                .store("c", "teal three", MemoryCategory::Daily, Some("s1"))
                .await
                .unwrap();
            memory
                .store_with_agent(
                    "d",
                    "teal four",
                    MemoryCategory::Core,
                    Some("s1"),
                    None,
                    None,
                    Some(&sibling_id),
                )
                .await
                .unwrap();
            (default_id, sibling_id)
        });
        let _ = sibling_id;
        for (key, day) in [("a", 1), ("b", 1), ("c", 1), ("d", 2)] {
            let stamp = Utc.with_ymd_and_hms(2026, 1, day, 12, 0, 0).unwrap();
            schema
                .admin
                .execute(
                    &format!(
                        "UPDATE {} SET created_at = $2, updated_at = $2 WHERE key = $1",
                        memory.qualified_table
                    ),
                    &[&key, &stamp],
                )
                .unwrap();
        }

        runtime.block_on(async {
            let session_hits = memory
                .recall("favourite color", 10, Some("s1"), None, None)
                .await
                .unwrap();
            let mut session_keys: Vec<_> =
                session_hits.into_iter().map(|entry| entry.key).collect();
            session_keys.sort();
            assert_eq!(session_keys, vec!["a", "c", "d"]);

            let agent_hits = memory
                .recall_for_agents(
                    &[default_id.as_str()],
                    "favourite color",
                    10,
                    Some("s1"),
                    None,
                    None,
                )
                .await
                .unwrap();
            let mut agent_keys: Vec<_> = agent_hits.into_iter().map(|entry| entry.key).collect();
            agent_keys.sort();
            assert_eq!(agent_keys, vec!["a", "c"]);

            let category_hits = memory
                .recall_impl(
                    "favourite color",
                    10,
                    Some("s1"),
                    None,
                    None,
                    None,
                    Some("core"),
                    false,
                )
                .await
                .unwrap();
            let mut category_keys: Vec<_> =
                category_hits.into_iter().map(|entry| entry.key).collect();
            category_keys.sort();
            assert_eq!(category_keys, vec!["a", "d"]);

            let time_hits = memory
                .recall(
                    "favourite color",
                    10,
                    Some("s1"),
                    None,
                    Some("2026-01-01T23:59:59Z"),
                )
                .await
                .unwrap();
            let mut time_keys: Vec<_> = time_hits.into_iter().map(|entry| entry.key).collect();
            time_keys.sort();
            assert_eq!(time_keys, vec!["a", "c"]);
        });
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_identity_guard_and_embedder_refresh_revalidate_dimensions() {
        let database_url = postgres_test_url();
        let mut schema = TestSchema::create(&database_url, "identity_guard");
        let runtime = vector_test_runtime();
        let embedder_a = TestEmbedding::new(4);
        let memory_a = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Hybrid,
            Arc::new(embedder_a),
            Some(test_identity("model-a", 4)),
            true,
        );
        runtime.block_on(async {
            memory_a
                .store("k", "teal paint", MemoryCategory::Core, None)
                .await
                .unwrap();
        });
        assert_eq!(
            memory_a.stored_embedding_identity().unwrap(),
            Some(test_identity("model-a", 4))
        );
        assert!(!embedding_is_null(
            &mut schema,
            &memory_a.qualified_table,
            "k"
        ));
        drop(memory_a);

        let embedder_b = TestEmbedding::new(4);
        let memory_b = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Hybrid,
            Arc::new(embedder_b),
            Some(test_identity("model-b", 4)),
            true,
        );
        assert!(memory_b.vector_ready());
        assert_eq!(
            memory_b.stored_embedding_identity().unwrap(),
            Some(test_identity("model-b", 4))
        );
        assert!(
            embedding_is_null(&mut schema, &memory_b.qualified_table, "k"),
            "changing the embedding identity must clear stored vectors"
        );

        runtime.block_on(async {
            memory_b
                .store("k2", "teal newer", MemoryCategory::Core, None)
                .await
                .unwrap();
        });
        assert!(!embedding_is_null(
            &mut schema,
            &memory_b.qualified_table,
            "k2"
        ));
        memory_b.refresh_embedder("custom:http://127.0.0.1:1", None, "model-c", 8);
        assert_eq!(
            memory_b.stored_embedding_identity().unwrap(),
            Some(EmbeddingIdentity {
                provider: "custom:http://127.0.0.1:1".to_string(),
                model: "model-c".to_string(),
                dimensions: 8,
            })
        );
        assert!(
            !memory_b.vector_ready(),
            "a refreshed embedder with mismatched dimensions must disable vector recall"
        );
        assert!(embedding_is_null(
            &mut schema,
            &memory_b.qualified_table,
            "k2"
        ));
        runtime.block_on(async {
            memory_b
                .store("k3", "keyword still works", MemoryCategory::Core, None)
                .await
                .unwrap();
            let hits = memory_b
                .recall("keyword", 5, None, None, None)
                .await
                .unwrap();
            assert_eq!(hits.len(), 1);
        });
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_reindex_backfills_nulls_and_is_race_safe() {
        let database_url = postgres_test_url();
        let mut schema = TestSchema::create(&database_url, "reindex_vec");
        let runtime = vector_test_runtime();
        let embedder = TestEmbedding::new(4);
        let memory = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Hybrid,
            Arc::new(embedder.clone()),
            Some(test_identity("model-a", 4)),
            true,
        );
        embedder.set_failing(true);
        runtime.block_on(async {
            memory
                .store("null_a", "teal alpha", MemoryCategory::Core, None)
                .await
                .unwrap();
            memory
                .store("null_b", "banana beta", MemoryCategory::Core, None)
                .await
                .unwrap();
        });
        assert!(embedding_is_null(
            &mut schema,
            &memory.qualified_table,
            "null_a"
        ));
        embedder.set_failing(false);
        let filled = runtime.block_on(async { memory.reindex().await.unwrap() });
        assert_eq!(filled, 2);
        assert!(!embedding_is_null(
            &mut schema,
            &memory.qualified_table,
            "null_a"
        ));
        assert!(!embedding_is_null(
            &mut schema,
            &memory.qualified_table,
            "null_b"
        ));

        embedder.set_failing(true);
        runtime.block_on(async {
            memory
                .store("race_row", "teal old", MemoryCategory::Core, None)
                .await
                .unwrap();
        });
        embedder.set_failing(false);
        let raced = Arc::new(AtomicBool::new(false));
        let raced_for_hook = raced.clone();
        let database_url_for_hook = database_url.clone();
        let table_for_hook = memory.qualified_table.clone();
        embedder.set_hook(move || {
            if raced_for_hook.swap(true, Ordering::SeqCst) {
                return;
            }
            // The async embedder runs on a Tokio runtime thread; the
            // synchronous PostgreSQL client must connect from a plain OS thread.
            let database_url = database_url_for_hook.clone();
            let table = table_for_hook.clone();
            std::thread::spawn(move || {
                let mut client = Client::connect(&database_url, NoTls).unwrap();
                client
                    .execute(
                        &format!(
                            "UPDATE {table}
                             SET content = 'concurrent new', embedding = '[1,0,0,0]'::VECTOR
                             WHERE key = 'race_row'"
                        ),
                        &[],
                    )
                    .unwrap();
            })
            .join()
            .unwrap();
        });
        let filled = runtime.block_on(async { memory.reindex().await.unwrap() });
        assert_eq!(
            filled, 0,
            "stale backfill must not overwrite a concurrent write"
        );
        let row = schema
            .admin
            .query_one(
                &format!(
                    "SELECT content, embedding::TEXT FROM {} WHERE key = 'race_row'",
                    memory.qualified_table
                ),
                &[],
            )
            .unwrap();
        assert_eq!(row.get::<_, String>(0), "concurrent new");
        assert_eq!(row.get::<_, String>(1), "[1,0,0,0]");
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_forget_purge_and_rename_keep_vectors_with_rows() {
        let database_url = postgres_test_url();
        let schema = TestSchema::create(&database_url, "vector_forget");
        let runtime = vector_test_runtime();
        let embedder = TestEmbedding::new(4);
        let memory = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Hybrid,
            Arc::new(embedder),
            Some(test_identity("model-a", 4)),
            true,
        );
        runtime.block_on(async {
            let default_id = memory.ensure_agent_uuid("default").await.unwrap();
            let sibling_id = memory.ensure_agent_uuid("sibling").await.unwrap();
            memory
                .store("forget_me", "teal one", MemoryCategory::Core, Some("s1"))
                .await
                .unwrap();
            assert!(memory.forget("forget_me").await.unwrap());
            assert_eq!(memory.count().await.unwrap(), 0);

            memory
                .store("purge_me", "teal two", MemoryCategory::Core, Some("s2"))
                .await
                .unwrap();
            assert_eq!(
                memory
                    .purge_session_for_agent("s2", &default_id)
                    .await
                    .unwrap(),
                1
            );
            assert_eq!(memory.count().await.unwrap(), 0);

            memory
                .store_with_agent(
                    "rename_me",
                    "teal three",
                    MemoryCategory::Core,
                    Some("s3"),
                    None,
                    None,
                    Some(&sibling_id),
                )
                .await
                .unwrap();
            assert_eq!(memory.rename_agent("sibling", "renamed").await.unwrap(), 1);
            let stored = memory
                .get_for_agent("rename_me", &sibling_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stored.content, "teal three");
            let hits = memory.recall("teal", 5, None, None, None).await.unwrap();
            assert_eq!(hits.len(), 1);
        });
    }

    #[test]
    fn identity_meta_keys_are_scoped_to_the_memory_table() {
        let first = PostgresMemory::identity_meta_keys("memories_a");
        let second = PostgresMemory::identity_meta_keys("memories_b");
        assert!(first.iter().all(|key| key.starts_with("memories_a:")));
        assert!(second.iter().all(|key| key.starts_with("memories_b:")));
        assert_ne!(first, second);
        assert_eq!(
            PostgresMemory::stale_meta_key("memories_a"),
            "memories_a:vectors_stale"
        );
    }

    #[test]
    fn parse_embedding_column_type_accepts_typed_vector_and_rejects_others() {
        assert_eq!(
            parse_embedding_column_type("vector(4)"),
            EmbeddingColumnState::Vector(4)
        );
        assert_eq!(
            parse_embedding_column_type("public.vector(1536)"),
            EmbeddingColumnState::Vector(1536)
        );
        assert_eq!(
            parse_embedding_column_type("vector"),
            EmbeddingColumnState::Unsupported("vector".to_string())
        );
        assert_eq!(
            parse_embedding_column_type("text"),
            EmbeddingColumnState::Unsupported("text".to_string())
        );
        assert_eq!(
            parse_embedding_column_type("vector(0)"),
            EmbeddingColumnState::Unsupported("vector(0)".to_string())
        );
    }

    #[test]
    fn vector_scope_clause_applies_session_agent_category_and_time_filters() {
        let time_filter = recall_time_filter(true, true, 6);
        let scope = recall_scope_clause(Some(4), Some(5), &time_filter);
        assert!(scope.contains("($2::TEXT IS NULL OR m.session_id = $2)"));
        assert!(scope.contains("m.agent_id = ANY($4)"));
        assert!(scope.contains("m.category = $5"));
        assert!(scope.contains("m.created_at >= $6::TEXT::TIMESTAMPTZ"));
        assert!(scope.contains("m.created_at <= $7::TEXT::TIMESTAMPTZ"));

        let vector_sql =
            PostgresMemory::build_vector_recall_sql("public.memories", "public.agents", &scope);
        assert!(vector_sql.contains("m.embedding <=> $1::TEXT::VECTOR"));
        assert!(vector_sql.contains("m.embedding IS NOT NULL"));
        assert!(vector_sql.contains("m.agent_id = ANY($4)"));
        assert!(vector_sql.contains("m.category = $5"));
        assert!(vector_sql.contains("LIMIT $3"));
        assert!(vector_sql.contains("LEAST(1.0"));
        assert!(vector_sql.contains("GREATEST(0.0"));

        let keyword_sql =
            PostgresMemory::build_keyword_recall_sql("public.memories", "public.agents", &scope);
        assert!(keyword_sql.contains("to_tsvector('simple', m.key || ' ' || m.content)"));
        assert!(keyword_sql.contains("m.session_id = $2"));
        assert!(keyword_sql.contains("LIMIT $3"));
    }
    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_preserves_legacy_index_names_and_hashes_indexes_for_second_table() {
        let database_url = postgres_test_url();
        let mut schema = TestSchema::create(&database_url, "legacy_indexes");
        let schema_ident = quote_identifier(&schema.name);
        schema
            .admin
            .batch_execute(&format!(
                "CREATE TABLE {schema_ident}.memories (
                    id TEXT PRIMARY KEY,
                    key TEXT NOT NULL,
                    content TEXT NOT NULL,
                    category TEXT NOT NULL,
                    created_at TIMESTAMPTZ NOT NULL,
                    updated_at TIMESTAMPTZ NOT NULL,
                    session_id TEXT,
                    agent_id TEXT
                );
                CREATE INDEX idx_memories_category ON {schema_ident}.memories(category);
                CREATE INDEX idx_memories_agent_id ON {schema_ident}.memories(agent_id);"
            ))
            .unwrap();
        let runtime = vector_test_runtime();
        let legacy = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Bm25,
            Arc::new(TestEmbedding::new(4)),
            None,
            false,
        );
        let second = new_vector_memory_on_table(
            &database_url,
            &schema,
            "memories_b",
            4,
            SearchMode::Bm25,
            Arc::new(TestEmbedding::new(4)),
            None,
            false,
        );
        runtime.block_on(async {
            legacy
                .store("k", "teal legacy", MemoryCategory::Core, None)
                .await
                .unwrap();
            second
                .store("k", "teal second", MemoryCategory::Core, None)
                .await
                .unwrap();
        });

        let legacy_indexes = table_index_names(&mut schema, "memories");
        assert!(
            legacy_indexes
                .iter()
                .any(|name| name == "idx_memories_category"),
            "legacy index name must be preserved: {legacy_indexes:?}"
        );
        assert!(
            legacy_indexes
                .iter()
                .any(|name| name == "idx_memories_agent_id"),
            "legacy agent_id index name must be preserved: {legacy_indexes:?}"
        );
        assert_eq!(
            legacy_indexes
                .iter()
                .filter(|name| name.ends_with("_idx_category") || name.ends_with("_idx_agent_id"))
                .count(),
            0,
            "hashed duplicates must not be created when legacy indexes exist: {legacy_indexes:?}"
        );
        assert!(
            legacy_indexes
                .iter()
                .any(|name| name.starts_with("zc_mem_") && name.ends_with("_idx_session_id")),
            "legacy table still gets hashed indexes for new index definitions: {legacy_indexes:?}"
        );

        let second_indexes = table_index_names(&mut schema, "memories_b");
        assert!(
            second_indexes
                .iter()
                .any(|name| name.starts_with("zc_mem_") && name.ends_with("_idx_category")),
            "second table gets its own hashed category index: {second_indexes:?}"
        );
        assert!(
            !second_indexes
                .iter()
                .any(|name| name == "idx_memories_category"),
            "second table must not reuse the legacy schema-wide index name: {second_indexes:?}"
        );
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_identity_is_scoped_per_memory_table() {
        let database_url = postgres_test_url();
        let mut schema = TestSchema::create(&database_url, "identity_tables");
        let runtime = vector_test_runtime();
        let memory_a = new_vector_memory_on_table(
            &database_url,
            &schema,
            "memories_a",
            4,
            SearchMode::Hybrid,
            Arc::new(TestEmbedding::new(4)),
            Some(test_identity("model-a", 4)),
            true,
        );
        let memory_b = new_vector_memory_on_table(
            &database_url,
            &schema,
            "memories_b",
            4,
            SearchMode::Hybrid,
            Arc::new(TestEmbedding::new(4)),
            Some(test_identity("model-b", 4)),
            true,
        );
        assert_eq!(
            memory_a.stored_embedding_identity().unwrap(),
            Some(test_identity("model-a", 4))
        );
        assert_eq!(
            memory_b.stored_embedding_identity().unwrap(),
            Some(test_identity("model-b", 4))
        );
        let index_suffixes = [
            "_idx_category",
            "_idx_session_id",
            "_idx_updated_at",
            "_idx_content_fts",
            "_idx_key_fts",
            "_idx_namespace",
            "_idx_agent_id",
        ];
        let indexes_a = table_index_names(&mut schema, "memories_a");
        let indexes_b = table_index_names(&mut schema, "memories_b");
        for suffix in index_suffixes {
            assert!(
                indexes_a
                    .iter()
                    .any(|name| name.starts_with("zc_mem_") && name.ends_with(suffix)),
                "table A is missing {suffix}: {indexes_a:?}"
            );
            assert!(
                indexes_b
                    .iter()
                    .any(|name| name.starts_with("zc_mem_") && name.ends_with(suffix)),
                "table B is missing {suffix}: {indexes_b:?}"
            );
        }
        assert!(
            indexes_a.iter().all(|name| !indexes_b.contains(name)),
            "hashed index names must be scoped per table: {indexes_a:?} vs {indexes_b:?}"
        );
        runtime.block_on(async {
            memory_a
                .store("a", "teal alpha", MemoryCategory::Core, None)
                .await
                .unwrap();
            memory_b
                .store("b", "teal beta", MemoryCategory::Core, None)
                .await
                .unwrap();
        });
        assert!(!embedding_is_null(
            &mut schema,
            &memory_a.qualified_table,
            "a"
        ));
        assert!(!embedding_is_null(
            &mut schema,
            &memory_b.qualified_table,
            "b"
        ));

        // Table A switching to model B must clear A's vectors, not treat B's
        // identity row as its own.
        drop(memory_a);
        let memory_a_model_b = new_vector_memory_on_table(
            &database_url,
            &schema,
            "memories_a",
            4,
            SearchMode::Hybrid,
            Arc::new(TestEmbedding::new(4)),
            Some(test_identity("model-b", 4)),
            true,
        );
        assert_eq!(
            memory_a_model_b.stored_embedding_identity().unwrap(),
            Some(test_identity("model-b", 4))
        );
        assert!(embedding_is_null(
            &mut schema,
            &memory_a_model_b.qualified_table,
            "a"
        ));
        assert!(
            !embedding_is_null(&mut schema, &memory_b.qualified_table, "b"),
            "changing table A's identity must not clear table B's vectors"
        );
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_disabling_and_reenabling_vectors_invalidates_old_embeddings() {
        let database_url = postgres_test_url();
        let mut schema = TestSchema::create(&database_url, "stale_toggle");
        let runtime = vector_test_runtime();
        let identity = Some(test_identity("model-a", 4));
        let enabled = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Hybrid,
            Arc::new(TestEmbedding::new(4)),
            identity.clone(),
            true,
        );
        let qualified_table = enabled.qualified_table.clone();
        runtime.block_on(async {
            enabled
                .store("k", "teal old content", MemoryCategory::Core, None)
                .await
                .unwrap();
        });
        assert!(!embedding_is_null(&mut schema, &qualified_table, "k"));
        drop(enabled);

        let disabled = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Bm25,
            Arc::new(TestEmbedding::new(4)),
            None,
            false,
        );
        runtime.block_on(async {
            disabled
                .store(
                    "k",
                    "updated while vectors disabled",
                    MemoryCategory::Core,
                    None,
                )
                .await
                .unwrap();
        });
        drop(disabled);

        let reenabled = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Hybrid,
            Arc::new(TestEmbedding::new(4)),
            identity,
            true,
        );
        assert!(embedding_is_null(&mut schema, &qualified_table, "k"));
        runtime.block_on(async {
            let hits = reenabled
                .recall("updated vectors disabled", 5, None, None, None)
                .await
                .unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].key, "k");
            assert_eq!(reenabled.reindex().await.unwrap(), 1);
        });
        assert!(!embedding_is_null(&mut schema, &qualified_table, "k"));
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_stale_identity_handle_does_not_write_or_search_new_model_vectors() {
        let database_url = postgres_test_url();
        let mut schema = TestSchema::create(&database_url, "identity_handles");
        let runtime = vector_test_runtime();
        let handle_a = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Embedding,
            Arc::new(TestEmbedding::new(4)),
            Some(test_identity("model-a", 4)),
            true,
        );
        let handle_b = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Hybrid,
            Arc::new(TestEmbedding::new(4)),
            Some(test_identity("model-b", 4)),
            true,
        );
        runtime.block_on(async {
            handle_b
                .store("b", "teal beta", MemoryCategory::Core, None)
                .await
                .unwrap();
            handle_a
                .store("a", "teal alpha", MemoryCategory::Core, None)
                .await
                .unwrap();
            let error = handle_a
                .recall("teal", 5, None, None, None)
                .await
                .expect_err("stale identity handle must not query new-model vectors");
            assert!(error.to_string().contains("embedding identity changed"));
            assert_eq!(handle_a.reindex().await.unwrap(), 0);
        });
        assert!(
            embedding_is_null(&mut schema, &handle_a.qualified_table, "a"),
            "stale handle must not write its old model's vector after another handle changed identity"
        );
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_recall_reads_settings_from_the_supplied_getter() {
        let database_url = postgres_test_url();
        let schema = TestSchema::create(&database_url, "dynamic_settings");
        let runtime = vector_test_runtime();
        let settings = Arc::new(RwLock::new(PostgresRecallSettings {
            search_mode: SearchMode::Embedding,
            vector_weight: 0.7,
            keyword_weight: 0.3,
            query_prefix: None,
        }));
        let settings_for_getter = Arc::clone(&settings);
        let memory = PostgresMemory::new_with_options(
            "ci",
            &database_url,
            &schema.name,
            "memories",
            Some(5),
            PostgresVectorOptions {
                enabled: true,
                dimensions: 4,
                recall_settings: Arc::new(move || settings_for_getter.read().clone()),
                embedder: Arc::new(TestEmbedding::new(4)),
                identity: Some(test_identity("model-a", 4)),
            },
        )
        .unwrap();
        runtime.block_on(async {
            memory
                .store("teal_key", "teal paint", MemoryCategory::Core, None)
                .await
                .unwrap();
            let embedding_hits = memory
                .recall("favourite color", 5, None, None, None)
                .await
                .unwrap();
            assert_eq!(embedding_hits.len(), 1);
            *settings.write() = PostgresRecallSettings {
                search_mode: SearchMode::Bm25,
                vector_weight: 0.7,
                keyword_weight: 0.3,
                query_prefix: None,
            };
            let keyword_hits = memory
                .recall("favourite color", 5, None, None, None)
                .await
                .unwrap();
            assert!(
                keyword_hits.is_empty(),
                "updated getter settings must be used without recreating the handle"
            );
        });
    }
    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_store_survives_unavailable_identity_metadata() {
        let database_url = postgres_test_url();
        let mut schema = TestSchema::create(&database_url, "meta_unavailable");
        let runtime = vector_test_runtime();
        let memory = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Hybrid,
            Arc::new(TestEmbedding::new(4)),
            Some(test_identity("model-a", 4)),
            true,
        );
        runtime.block_on(async {
            memory
                .store("k", "teal old content", MemoryCategory::Core, None)
                .await
                .unwrap();
        });
        assert!(!embedding_is_null(
            &mut schema,
            &memory.qualified_table,
            "k"
        ));

        schema
            .admin
            .batch_execute(&format!(
                "ALTER TABLE {}.memory_meta RENAME TO memory_meta_hidden",
                quote_identifier(&schema.name)
            ))
            .unwrap();

        runtime.block_on(async {
            memory
                .store(
                    "k",
                    "updated content without metadata",
                    MemoryCategory::Core,
                    None,
                )
                .await
                .unwrap();
            memory
                .store(
                    "k2",
                    "second row without metadata",
                    MemoryCategory::Core,
                    None,
                )
                .await
                .unwrap();
            let hits = memory
                .recall("updated content", 5, None, None, None)
                .await
                .unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].key, "k");
            assert_eq!(
                memory.reindex().await.unwrap(),
                0,
                "reindex must stop cleanly when metadata is unavailable"
            );
        });
        assert!(embedding_is_null(&mut schema, &memory.qualified_table, "k"));
        assert!(embedding_is_null(
            &mut schema,
            &memory.qualified_table,
            "k2"
        ));
    }
    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_store_fallback_marks_vectors_stale_and_reindex_rebuilds() {
        let database_url = postgres_test_url();
        let mut schema = TestSchema::create(&database_url, "stale_fallback");
        let runtime = vector_test_runtime();
        let memory = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Hybrid,
            Arc::new(TestEmbedding::new(4)),
            Some(test_identity("model-a", 4)),
            true,
        );
        runtime.block_on(async {
            memory
                .store("k", "teal old content", MemoryCategory::Core, None)
                .await
                .unwrap();
        });
        assert!(!embedding_is_null(
            &mut schema,
            &memory.qualified_table,
            "k"
        ));

        // Simulate a role that can update content columns but cannot write the
        // embedding column, so both embedding-aware writes fail.
        schema
            .admin
            .batch_execute(&format!(
                "ALTER TABLE {} RENAME COLUMN embedding TO embedding_old",
                memory.qualified_table
            ))
            .unwrap();
        runtime.block_on(async {
            memory
                .store("k", "updated content", MemoryCategory::Core, None)
                .await
                .unwrap();
            assert_eq!(
                memory.reindex().await.unwrap(),
                0,
                "reindex cannot rebuild while the embedding column is unwritable"
            );
        });

        // Restore the column before testing recall: the old vector is readable
        // again, so only the stale marker can keep it out of vector results.
        schema
            .admin
            .batch_execute(&format!(
                "ALTER TABLE {} RENAME COLUMN embedding_old TO embedding",
                memory.qualified_table
            ))
            .unwrap();
        runtime.block_on(async {
            let stale_hits = memory.recall("teal", 5, None, None, None).await.unwrap();
            assert!(
                stale_hits.is_empty(),
                "old vectors must be excluded from recall once the table is marked stale"
            );
            let keyword_hits = memory
                .recall("updated content", 5, None, None, None)
                .await
                .unwrap();
            assert_eq!(keyword_hits.len(), 1);
            assert_eq!(memory.reindex().await.unwrap(), 1);
            let hits = memory
                .recall("updated content", 5, None, None, None)
                .await
                .unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].key, "k");
        });
        assert!(!embedding_is_null(
            &mut schema,
            &memory.qualified_table,
            "k"
        ));
    }
    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_store_fails_when_vector_cannot_be_cleared_or_marked_stale() {
        let database_url = postgres_test_url();
        let mut schema = TestSchema::create(&database_url, "stale_both_unavailable");
        let runtime = vector_test_runtime();
        let memory = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Hybrid,
            Arc::new(TestEmbedding::new(4)),
            Some(test_identity("model-a", 4)),
            true,
        );
        runtime.block_on(async {
            memory
                .store("k", "teal old content", MemoryCategory::Core, None)
                .await
                .unwrap();
        });
        let schema_ident = quote_identifier(&schema.name);
        schema
            .admin
            .batch_execute(&format!(
                "ALTER TABLE {} RENAME COLUMN embedding TO embedding_old;
                 ALTER TABLE {schema_ident}.memory_meta RENAME TO memory_meta_hidden;",
                memory.qualified_table
            ))
            .unwrap();
        runtime.block_on(async {
            let error = memory
                .store("k", "updated content", MemoryCategory::Core, None)
                .await
                .expect_err(
                    "write must fail when neither vector clearing nor stale marking can succeed",
                );
            assert!(
                error
                    .to_string()
                    .contains("old embedding could not be cleared")
            );
        });
        let content: String = schema
            .admin
            .query_one(
                &format!(
                    "SELECT content FROM {} WHERE key = 'k'",
                    memory.qualified_table
                ),
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(content, "teal old content");

        schema
            .admin
            .batch_execute(&format!(
                "ALTER TABLE {} RENAME COLUMN embedding_old TO embedding;
                 ALTER TABLE {schema_ident}.memory_meta_hidden RENAME TO memory_meta;",
                memory.qualified_table
            ))
            .unwrap();
        runtime.block_on(async {
            let hits = memory.recall("teal", 5, None, None, None).await.unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].key, "k");
            assert_eq!(hits[0].content, "teal old content");
            assert_eq!(memory.reindex().await.unwrap(), 0);
            let hits = memory.recall("teal", 5, None, None, None).await.unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].content, "teal old content");
        });
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_store_inserts_new_key_when_vector_and_metadata_unavailable() {
        let database_url = postgres_test_url();
        let mut schema = TestSchema::create(&database_url, "new_key_no_vector");
        let runtime = vector_test_runtime();
        let memory = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Hybrid,
            Arc::new(TestEmbedding::new(4)),
            Some(test_identity("model-a", 4)),
            true,
        );
        let schema_ident = quote_identifier(&schema.name);
        schema
            .admin
            .batch_execute(&format!(
                "ALTER TABLE {} RENAME COLUMN embedding TO embedding_old;
                 ALTER TABLE {schema_ident}.memory_meta RENAME TO memory_meta_hidden;",
                memory.qualified_table
            ))
            .unwrap();
        runtime.block_on(async {
            memory
                .store("fresh_key", "fresh content", MemoryCategory::Core, None)
                .await
                .expect("a new key has no old vector and should still be inserted");
        });
        let content: String = schema
            .admin
            .query_one(
                &format!(
                    "SELECT content FROM {} WHERE key = 'fresh_key'",
                    memory.qualified_table
                ),
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(content, "fresh content");

        schema
            .admin
            .batch_execute(&format!(
                "ALTER TABLE {} RENAME COLUMN embedding_old TO embedding;
                 ALTER TABLE {schema_ident}.memory_meta_hidden RENAME TO memory_meta;",
                memory.qualified_table
            ))
            .unwrap();
        runtime.block_on(async {
            let hits = memory
                .recall("fresh content", 5, None, None, None)
                .await
                .unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].key, "fresh_key");
            assert_eq!(memory.reindex().await.unwrap(), 1);
        });
        assert!(!embedding_is_null(
            &mut schema,
            &memory.qualified_table,
            "fresh_key"
        ));
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_disabled_handle_invalidates_vectors_written_after_it_opened() {
        let database_url = postgres_test_url();
        let runtime = vector_test_runtime();
        let schema = TestSchema::create(&database_url, "disabled_live_writer");
        let disabled = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Bm25,
            Arc::new(TestEmbedding::new(4)),
            None,
            false,
        );
        let enabled = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Hybrid,
            Arc::new(TestEmbedding::new(4)),
            Some(test_identity("model-a", 4)),
            true,
        );
        runtime.block_on(async {
            enabled
                .store("k", "teal old content", MemoryCategory::Core, None)
                .await
                .unwrap();
            disabled
                .store("k", "updated while disabled", MemoryCategory::Core, None)
                .await
                .unwrap();
            let old_vector_hits = enabled.recall("teal", 5, None, None, None).await.unwrap();
            assert!(
                old_vector_hits.is_empty(),
                "plain write from a live disabled handle must clear or invalidate the old vector"
            );
            let keyword_hits = enabled
                .recall("updated while disabled", 5, None, None, None)
                .await
                .unwrap();
            assert_eq!(keyword_hits.len(), 1);
            assert_eq!(keyword_hits[0].key, "k");
        });
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_recall_checks_identity_and_vectors_in_one_snapshot() {
        let database_url = postgres_test_url();
        let runtime = vector_test_runtime();
        let schema = TestSchema::create(&database_url, "recall_snapshot");
        let memory = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Embedding,
            Arc::new(TestEmbedding::new(4)),
            Some(test_identity("model-a", 4)),
            true,
        );
        runtime.block_on(async {
            memory
                .store("old_row", "banana bread", MemoryCategory::Core, None)
                .await
                .unwrap();
        });
        let qualified_table = memory.qualified_table.clone();
        let qualified_meta = memory.qualified_meta.clone();
        let qualified_agents = memory.qualified_agents.clone();
        let schema_name_for_admin = schema.name.clone();
        let database_url_for_admin = database_url.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel();
        let admin = std::thread::spawn(move || {
            let mut client =
                Client::connect(&database_url_for_admin, NoTls).expect("admin connection");
            let mut tx = client.transaction().expect("admin transaction");
            tx.batch_execute(&format!(
                "LOCK TABLE {qualified_table} IN ACCESS EXCLUSIVE MODE"
            ))
            .expect("lock memories table");
            locked_tx.send(()).expect("signal lock acquired");
            go_rx.recv().expect("wait for recall start");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let blocked: bool = tx
                    .query_one(
                        "SELECT EXISTS (
                            SELECT 1 FROM pg_locks l
                            JOIN pg_class c ON c.oid = l.relation
                            JOIN pg_namespace n ON n.oid = c.relnamespace
                            WHERE NOT l.granted
                              AND n.nspname = $1
                              AND c.relname = 'memories'
                        )",
                        &[&schema_name_for_admin],
                    )
                    .expect("poll blocked recall")
                    .get(0);
                if blocked {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "recall never blocked on the memories lock"
                );
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            let model_key = PostgresMemory::identity_meta_keys("memories")[1].clone();
            tx.execute(
                &format!("UPDATE {qualified_meta} SET value = $1 WHERE key = $2"),
                &[&"model-b", &model_key],
            )
            .expect("switch stored model while recall is paused");
            let default_id: String = tx
                .query_one(
                    &format!("SELECT id FROM {qualified_agents} WHERE alias = 'default' LIMIT 1"),
                    &[],
                )
                .expect("default agent")
                .get(0);
            tx.execute(
                &format!(
                    "INSERT INTO {qualified_table}
                        (id, key, content, category, created_at, updated_at, agent_id, embedding)
                     VALUES ($1, $2, $3, 'core', NOW(), NOW(), $4, $5::TEXT::VECTOR)"
                ),
                &[
                    &Uuid::new_v4().to_string(),
                    &"new_row",
                    &"new row content",
                    &default_id,
                    &"[1,0,0,0]",
                ],
            )
            .expect("write vector from another connection");
            tx.commit().expect("commit concurrent model change");
        });

        locked_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("admin lock acquired");
        go_tx.send(()).expect("release admin poll");
        let hits = runtime.block_on(async {
            memory
                .recall("favourite color", 10, None, None, None)
                .await
                .unwrap()
        });
        admin.join().expect("admin thread should finish");
        assert!(
            hits.iter().all(|entry| entry.key != "new_row"),
            "recall must use one snapshot for identity checks and vector search: {hits:?}"
        );
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_hybrid_recall_reads_keyword_and_vectors_from_one_snapshot() {
        let database_url = postgres_test_url();
        let runtime = vector_test_runtime();
        let mut schema = TestSchema::create(&database_url, "hybrid_snapshot");
        let memory = new_vector_memory(
            &database_url,
            &schema,
            4,
            SearchMode::Hybrid,
            Arc::new(TestEmbedding::new(4)),
            Some(test_identity("model-a", 4)),
            true,
        );
        runtime.block_on(async {
            memory
                .store("k", "teal old content", MemoryCategory::Core, None)
                .await
                .unwrap();
        });
        let qualified_table = memory.qualified_table.clone();
        let qualified_agents = memory.qualified_agents.clone();
        let schema_name_for_admin = schema.name.clone();
        let database_url_for_admin = database_url.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel();
        let admin = std::thread::spawn(move || {
            let mut client =
                Client::connect(&database_url_for_admin, NoTls).expect("admin connection");
            let mut tx = client.transaction().expect("admin transaction");
            tx.batch_execute(&format!(
                "LOCK TABLE {qualified_agents} IN ACCESS EXCLUSIVE MODE"
            ))
            .expect("lock agents table");
            locked_tx.send(()).expect("signal lock acquired");
            go_rx.recv().expect("wait for recall start");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let blocked: bool = tx
                    .query_one(
                        "SELECT EXISTS (
                            SELECT 1 FROM pg_locks l
                            JOIN pg_class c ON c.oid = l.relation
                            JOIN pg_namespace n ON n.oid = c.relnamespace
                            WHERE NOT l.granted
                              AND n.nspname = $1
                              AND c.relname = 'agents'
                        )",
                        &[&schema_name_for_admin],
                    )
                    .expect("poll blocked recall")
                    .get(0);
                if blocked {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "recall never blocked on the agents lock"
                );
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            tx.execute(
                &format!(
                    "UPDATE {qualified_table}
                     SET content = $1, embedding = $2::TEXT::VECTOR, updated_at = NOW()
                     WHERE key = $3"
                ),
                &[&"whale updated", &"[0,1,0,0]", &"k"],
            )
            .expect("replace content and vector while recall is paused");
            tx.commit().expect("commit concurrent update");
        });

        locked_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("admin lock acquired");
        go_tx.send(()).expect("release admin poll");
        let hits =
            runtime.block_on(async { memory.recall("teal", 5, None, None, None).await.unwrap() });
        admin.join().expect("admin thread should finish");
        let content: String = schema
            .admin
            .query_one(
                &format!(
                    "SELECT content FROM {} WHERE key = 'k'",
                    memory.qualified_table
                ),
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(content, "whale updated");
        assert_eq!(hits.len(), 1, "recall should return the snapshot row");
        assert_eq!(
            hits[0].content, "teal old content",
            "hybrid recall must not mix snapshots"
        );
        let score = hits[0].score.expect("hybrid score");
        assert!(
            score > 0.9,
            "old keyword content must keep the matching old vector score, got {score}"
        );
    }
}
