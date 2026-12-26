use anyhow::{Context, Result, bail};
use directories::UserDirs;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use zeroclaw_config::schema::Config;
use zeroclaw_memory::{self, Memory, MemoryCategory};

#[derive(Debug, Clone)]
struct SourceEntry {
    key: String,
    content: String,
    category: MemoryCategory,
}

#[derive(Debug, Default)]
struct MigrationStats {
    from_sqlite: usize,
    from_markdown: usize,
    imported: usize,
    skipped_unchanged: usize,
    renamed_conflicts: usize,
}

pub async fn handle_command(command: crate::MigrateCommands, config: &Config) -> Result<()> {
    match command {
        crate::MigrateCommands::Openclaw {
            source,
            agent,
            dry_run,
            reindex,
        } => migrate_openclaw_memory(config, source, agent, dry_run, reindex).await,
        crate::MigrateCommands::SessionOwnership {
            list,
            claim,
            agent_alias,
            yes,
        } => crate::commands::migrate_session_ownership::handle(
            list,
            claim,
            agent_alias,
            yes,
            config,
        ),
    }
}

pub async fn migrate_openclaw_memory(
    config: &Config,
    source_workspace: Option<PathBuf>,
    agent: Option<String>,
    dry_run: bool,
    reindex: bool,
) -> Result<()> {
    let source_workspace = resolve_openclaw_workspace(source_workspace)?;
    if !source_workspace.exists() {
        bail!(
            "OpenClaw workspace not found at {}. Pass --source <path> if needed.",
            source_workspace.display()
        );
    }

    if paths_equal(&source_workspace, &config.data_dir) {
        bail!("Source workspace matches current ZeroClaw workspace; refusing self-migration");
    }

    let target_agent = resolve_target_agent(config, agent.as_deref())?;

    let mut stats = MigrationStats::default();
    let entries = collect_source_entries(&source_workspace, &mut stats)?;

    if entries.is_empty() {
        println!(
            "No importable memory found in {}",
            source_workspace.display()
        );
        println!("Checked for: memory/brain.db, MEMORY.md, memory/*.md");
        return Ok(());
    }

    if dry_run {
        println!("🔎 Dry run: OpenClaw migration preview");
        println!("  Source: {}", source_workspace.display());
        println!("  Target: {}", config.data_dir.display());
        if let Some(alias) = &target_agent {
            println!(
                "  {}",
                zeroclaw_i18n::get_required_cli_string_with_args(
                    "cli-migrate-openclaw-target-agent",
                    &[("alias", alias.as_str())],
                )
            );
        }
        println!("  Candidates: {}", entries.len());
        println!("    - from sqlite:   {}", stats.from_sqlite);
        println!("    - from markdown: {}", stats.from_markdown);
        println!();
        if reindex {
            println!("Reindex requested: indexes would be rebuilt after import.");
        }
        println!("Run without --dry-run to import these entries.");
        return Ok(());
    }

    if let Some(backup_dir) = backup_target_memory(&config.data_dir)? {
        println!("🛟 Backup created: {}", backup_dir.display());
    }

    let memory = target_memory_backend(config)?;
    // Rows written without an agent land on the backend's implicit
    // `default` agent, which an agent with any other alias cannot read.
    let agent_id = match &target_agent {
        Some(alias) => Some(memory.ensure_agent_uuid(alias).await?),
        None => None,
    };
    let agent_id = agent_id.as_deref();

    for (idx, entry) in entries.into_iter().enumerate() {
        let mut key = entry.key.trim().to_string();
        if key.is_empty() {
            key = format!("openclaw_{idx}");
        }

        if let Some(existing) = get_target_entry(memory.as_ref(), &key, agent_id).await? {
            if existing.content.trim() == entry.content.trim() {
                stats.skipped_unchanged += 1;
                continue;
            }

            let renamed = next_available_key(memory.as_ref(), &key, agent_id).await?;
            key = renamed;
            stats.renamed_conflicts += 1;
        }

        memory
            .store_with_agent(
                &key,
                &entry.content,
                entry.category,
                None,
                None,
                None,
                agent_id,
            )
            .await?;
        stats.imported += 1;
    }

    println!("✅ OpenClaw memory migration complete");
    println!("  Source: {}", source_workspace.display());
    println!("  Target: {}", config.data_dir.display());
    if let Some(alias) = &target_agent {
        println!(
            "  {}",
            zeroclaw_i18n::get_required_cli_string_with_args(
                "cli-migrate-openclaw-target-agent",
                &[("alias", alias.as_str())],
            )
        );
    }
    println!("  Imported:         {}", stats.imported);
    println!("  Skipped unchanged:{}", stats.skipped_unchanged);
    println!("  Renamed conflicts:{}", stats.renamed_conflicts);
    println!("  Source sqlite rows:{}", stats.from_sqlite);
    println!("  Source markdown:   {}", stats.from_markdown);
    if reindex {
        // The import above deliberately goes through a NoopEmbedding-backed
        // handle for speed, so reindex through a second handle with the
        // configured embedder wired in - the same construction `zeroclaw
        // memory reindex` uses - otherwise the backfill could never compute
        // an embedding regardless of the operator's embedding config.
        drop(memory);
        let reindex_memory = reindex_memory_backend(config)?;
        let reembedded = reindex_memory.reindex().await?;
        println!("  Reindexed:         yes ({reembedded} embeddings backfilled; FTS rebuilt)");
    }

    Ok(())
}

/// Pick the agent whose memory receives the imported rows.
///
/// Returns `None` for the Markdown backend, whose migration target is the
/// install-wide workspace rather than an agent-owned store. For SQL-backed
/// stores, `--agent` must name a configured agent; without it the only
/// configured agent is used, and several agents require an explicit choice.
/// An install with no configured agents keeps the implicit `default` owner.
fn resolve_target_agent(config: &Config, requested: Option<&str>) -> Result<Option<String>> {
    let backend = zeroclaw_memory::backend_kind_from_dotted(&config.memory.backend);
    if zeroclaw_memory::classify_memory_backend(&backend)
        == zeroclaw_memory::MemoryBackendKind::Markdown
    {
        if requested.is_some() {
            bail!(zeroclaw_i18n::get_required_cli_string(
                "cli-migrate-openclaw-agent-markdown-unsupported"
            ));
        }
        return Ok(None);
    }

    let mut aliases: Vec<&str> = config.agents.keys().map(String::as_str).collect();
    aliases.sort_unstable();

    let alias = match requested {
        Some(alias) if config.agents.contains_key(alias) => alias,
        Some(alias) => {
            let configured = if aliases.is_empty() {
                zeroclaw_i18n::get_required_cli_string("cli-migrate-openclaw-no-agents")
            } else {
                aliases.join(", ")
            };
            bail!(zeroclaw_i18n::get_required_cli_string_with_args(
                "cli-migrate-openclaw-agent-not-configured",
                &[("alias", alias), ("agents", configured.as_str())],
            ));
        }
        None => match aliases.as_slice() {
            [] => return Ok(Some("default".to_string())),
            [only] => only,
            _ => bail!(zeroclaw_i18n::get_required_cli_string_with_args(
                "cli-migrate-openclaw-agent-choice-required",
                &[("agents", aliases.join(", ").as_str())],
            )),
        },
    };

    // The import writes to the install-wide store. Agents on workspace
    // Markdown or with memory disabled never read it, so importing for them
    // would report success while the agent sees nothing.
    use zeroclaw_config::multi_agent::MemoryBackendKind as AgentBackend;
    let agent_backend = config.agents[alias].memory.backend;
    if matches!(agent_backend, AgentBackend::Markdown | AgentBackend::None) {
        let agent_backend = zeroclaw_memory::configured_memory_backend(config, Some(alias));
        bail!(zeroclaw_i18n::get_required_cli_string_with_args(
            "cli-migrate-openclaw-agent-backend-incompatible",
            &[
                ("alias", alias),
                ("backend", agent_backend.as_str()),
                ("store", backend.as_str()),
            ],
        ));
    }

    Ok(Some(alias.to_string()))
}

async fn get_target_entry(
    memory: &dyn Memory,
    key: &str,
    agent_id: Option<&str>,
) -> Result<Option<zeroclaw_memory::MemoryEntry>> {
    match agent_id {
        Some(agent_id) => memory.get_for_agent(key, agent_id).await,
        None => memory.get(key).await,
    }
}

fn target_memory_backend(config: &Config) -> Result<Box<dyn Memory>> {
    let backend = zeroclaw_memory::backend_kind_from_dotted(&config.memory.backend);
    if zeroclaw_memory::classify_memory_backend(&backend)
        == zeroclaw_memory::MemoryBackendKind::Qdrant
    {
        bail!(zeroclaw_i18n::get_required_cli_string(
            "cli-migrate-openclaw-qdrant-unsupported"
        ));
    }
    zeroclaw_memory::create_memory_for_migration(config)
}

/// Memory handle for the post-import `--reindex` pass, with the configured
/// embedder resolved and wired in. Mirrors `zeroclaw memory reindex`
/// (`create_memory_with_embedder` in the CLI): same storage resolution, same
/// embedding-route handling, so `migrate openclaw --reindex` is equivalent to
/// running the standalone reindex command right after the import.
fn reindex_memory_backend(config: &Config) -> Result<Box<dyn Memory>> {
    zeroclaw_memory::create_memory_from_config(config)
}

fn collect_source_entries(
    source_workspace: &Path,
    stats: &mut MigrationStats,
) -> Result<Vec<SourceEntry>> {
    let mut entries = Vec::new();

    let sqlite_path = source_workspace.join("memory").join("brain.db");
    let sqlite_entries = read_openclaw_sqlite_entries(&sqlite_path)?;
    stats.from_sqlite = sqlite_entries.len();
    entries.extend(sqlite_entries);

    let markdown_entries = read_openclaw_markdown_entries(source_workspace)?;
    stats.from_markdown = markdown_entries.len();
    entries.extend(markdown_entries);

    // De-dup exact duplicates to make re-runs deterministic.
    let mut seen = HashSet::new();
    entries.retain(|entry| {
        let sig = format!("{}\u{0}{}\u{0}{}", entry.key, entry.content, entry.category);
        seen.insert(sig)
    });

    Ok(entries)
}

fn read_openclaw_sqlite_entries(db_path: &Path) -> Result<Vec<SourceEntry>> {
    if !db_path.exists() {
        return Ok(Vec::new());
    }

    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("Failed to open source db {}", db_path.display()))?;

    let table_exists: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type='table' AND name='memories' LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?;

    if table_exists.is_none() {
        return Ok(Vec::new());
    }

    let columns = table_columns(&conn, "memories")?;
    let key_expr = pick_column_expr(&columns, &["key", "id", "name"], "CAST(rowid AS TEXT)");
    let Some(content_expr) =
        pick_optional_column_expr(&columns, &["content", "value", "text", "memory"])
    else {
        bail!("OpenClaw memories table found but no content-like column was detected");
    };
    let category_expr = pick_column_expr(&columns, &["category", "kind", "type"], "'core'");

    let sql = format!(
        "SELECT {key_expr} AS key, {content_expr} AS content, {category_expr} AS category FROM memories"
    );

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;

    let mut entries = Vec::new();
    let mut idx = 0_usize;

    while let Some(row) = rows.next()? {
        let key: String = row
            .get(0)
            .unwrap_or_else(|_| format!("openclaw_sqlite_{idx}"));
        let content: String = row.get(1).unwrap_or_default();
        let category_raw: String = row.get(2).unwrap_or_else(|_| "core".to_string());

        if content.trim().is_empty() {
            continue;
        }

        entries.push(SourceEntry {
            key: normalize_key(&key, idx),
            content: content.trim().to_string(),
            category: parse_category(&category_raw),
        });

        idx += 1;
    }

    Ok(entries)
}

fn read_openclaw_markdown_entries(source_workspace: &Path) -> Result<Vec<SourceEntry>> {
    let mut all = Vec::new();

    let core_path = source_workspace.join("MEMORY.md");
    if core_path.exists() {
        let content = fs::read_to_string(&core_path)?;
        all.extend(parse_markdown_file(
            &core_path,
            &content,
            MemoryCategory::Core,
            "openclaw_core",
        ));
    }

    let daily_dir = source_workspace.join("memory");
    if daily_dir.exists() {
        for file in fs::read_dir(&daily_dir)? {
            let file = file?;
            let path = file.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
                continue;
            }
            let content = fs::read_to_string(&path)?;
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("openclaw_daily");
            all.extend(parse_markdown_file(
                &path,
                &content,
                MemoryCategory::Daily,
                stem,
            ));
        }
    }

    Ok(all)
}

#[allow(clippy::needless_pass_by_value)]
fn parse_markdown_file(
    _path: &Path,
    content: &str,
    default_category: MemoryCategory,
    stem: &str,
) -> Vec<SourceEntry> {
    let mut entries = Vec::new();

    for (idx, raw_line) in content.lines().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let line = trimmed.strip_prefix("- ").unwrap_or(trimmed);
        let (key, text) = match parse_structured_memory_line(line) {
            Some((k, v)) => (normalize_key(k, idx), v.trim().to_string()),
            None => (
                format!("openclaw_{stem}_{}", idx + 1),
                line.trim().to_string(),
            ),
        };

        if text.is_empty() {
            continue;
        }

        entries.push(SourceEntry {
            key,
            content: text,
            category: default_category.clone(),
        });
    }

    entries
}

fn parse_structured_memory_line(line: &str) -> Option<(&str, &str)> {
    if !line.starts_with("**") {
        return None;
    }

    let rest = line.strip_prefix("**")?;
    let key_end = rest.find("**:")?;
    let key = rest.get(..key_end)?.trim();
    let value = rest.get(key_end + 3..)?.trim();

    if key.is_empty() || value.is_empty() {
        return None;
    }

    Some((key, value))
}

fn parse_category(raw: &str) -> MemoryCategory {
    match raw.trim().to_ascii_lowercase().as_str() {
        "core" | "" => MemoryCategory::Core,
        "daily" => MemoryCategory::Daily,
        "conversation" => MemoryCategory::Conversation,
        other => MemoryCategory::Custom(other.to_string()),
    }
}

fn normalize_key(key: &str, fallback_idx: usize) -> String {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return format!("openclaw_{fallback_idx}");
    }
    trimmed.to_string()
}

async fn next_available_key(
    memory: &dyn Memory,
    base: &str,
    agent_id: Option<&str>,
) -> Result<String> {
    for i in 1..=10_000 {
        let candidate = format!("{base}__openclaw_{i}");
        if get_target_entry(memory, &candidate, agent_id)
            .await?
            .is_none()
        {
            return Ok(candidate);
        }
    }

    bail!("Unable to allocate non-conflicting key for '{base}'")
}

fn table_columns(conn: &Connection, table: &str) -> Result<Vec<String>> {
    let pragma = format!("PRAGMA table_info({table})");
    let mut stmt = conn.prepare(&pragma)?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;

    let mut cols = Vec::new();
    for col in rows {
        cols.push(col?.to_ascii_lowercase());
    }

    Ok(cols)
}

fn pick_optional_column_expr(columns: &[String], candidates: &[&str]) -> Option<String> {
    candidates
        .iter()
        .find(|candidate| columns.iter().any(|c| c == *candidate))
        .map(std::string::ToString::to_string)
}

fn pick_column_expr(columns: &[String], candidates: &[&str], fallback: &str) -> String {
    pick_optional_column_expr(columns, candidates).unwrap_or_else(|| fallback.to_string())
}

fn resolve_openclaw_workspace(source: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(src) = source {
        return Ok(src);
    }

    let home = UserDirs::new()
        .map(|u| u.home_dir().to_path_buf())
        .context("Could not find home directory")?;

    Ok(home.join(".openclaw").join("workspace"))
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

fn backup_target_memory(workspace_dir: &Path) -> Result<Option<PathBuf>> {
    let timestamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let backup_root = workspace_dir
        .join("memory")
        .join("migrations")
        .join(format!("openclaw-{timestamp}"));

    let mut copied_any = false;
    fs::create_dir_all(&backup_root)?;

    let files_to_copy = [
        workspace_dir.join("memory").join("brain.db"),
        workspace_dir.join("MEMORY.md"),
    ];

    for source in files_to_copy {
        if source.exists() {
            let Some(name) = source.file_name() else {
                continue;
            };
            fs::copy(&source, backup_root.join(name))?;
            copied_any = true;
        }
    }

    let daily_dir = workspace_dir.join("memory");
    if daily_dir.exists() {
        let daily_backup = backup_root.join("daily");
        for file in fs::read_dir(&daily_dir)? {
            let file = file?;
            let path = file.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
                continue;
            }
            fs::create_dir_all(&daily_backup)?;
            let Some(name) = path.file_name() else {
                continue;
            };
            fs::copy(&path, daily_backup.join(name))?;
            copied_any = true;
        }
    }

    if copied_any {
        Ok(Some(backup_root))
    } else {
        let _ = fs::remove_dir_all(&backup_root);
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use tempfile::TempDir;
    use zeroclaw_config::schema::{Config, MemoryConfig};
    use zeroclaw_memory::SqliteMemory;

    fn test_config(workspace: &Path) -> Config {
        Config {
            data_dir: workspace.to_path_buf(),
            config_path: workspace.join("config.toml"),
            memory: MemoryConfig {
                backend: "sqlite".to_string(),
                ..MemoryConfig::default()
            },
            ..Config::default()
        }
    }

    #[tokio::test]
    async fn migration_reindex_uses_the_canonical_embedding_model() {
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let target = TempDir::new().unwrap();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .and(body_partial_json(
                serde_json::json!({"model": "embedding-test"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"embedding": [0.1, 0.2], "index": 0}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let mut config = test_config(target.path());
        config.providers = toml::from_str(&format!(
            r#"
[connections."embedding.gateway.prod"]
kind = "custom"
uri = "{}/v1"
[models."embedding.search.prod"]
capability = "embedding"
provider = "embedding.gateway.prod"
model = "embedding-test"
[models."embedding.search.prod".metadata]
dimensions = 2
"#,
            server.uri()
        ))
        .unwrap();
        config.memory.embedding_provider = "none".into();
        config.memory.embedding_model_ref = Some("embedding.search.prod".into());
        let imported = SqliteMemory::new("test", target.path()).unwrap();
        imported
            .store("imported", "historical content", MemoryCategory::Core, None)
            .await
            .unwrap();
        drop(imported);

        let memory = reindex_memory_backend(&config).unwrap();
        assert_eq!(memory.reindex().await.unwrap(), 1);
        let conn = Connection::open(target.path().join("memory/brain.db")).unwrap();
        let embedded: bool = conn
            .query_row(
                "SELECT embedding IS NOT NULL FROM memories WHERE key = 'imported'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(embedded);
    }

    #[test]
    fn parse_structured_markdown_line() {
        let line = "**user_pref**: likes Rust";
        let parsed = parse_structured_memory_line(line).unwrap();
        assert_eq!(parsed.0, "user_pref");
        assert_eq!(parsed.1, "likes Rust");
    }

    #[test]
    fn parse_unstructured_markdown_generates_key() {
        let entries = parse_markdown_file(
            Path::new("/tmp/MEMORY.md"),
            "- plain note",
            MemoryCategory::Core,
            "core",
        );
        assert_eq!(entries.len(), 1);
        assert!(entries[0].key.starts_with("openclaw_core_"));
        assert_eq!(entries[0].content, "plain note");
    }

    #[test]
    fn sqlite_reader_supports_legacy_value_column() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("brain.db");
        let conn = Connection::open(&db_path).unwrap();

        conn.execute_batch("CREATE TABLE memories (key TEXT, value TEXT, type TEXT);")
            .unwrap();
        conn.execute(
            "INSERT INTO memories (key, value, type) VALUES (?1, ?2, ?3)",
            params!["legacy_key", "legacy_value", "daily"],
        )
        .unwrap();

        let rows = read_openclaw_sqlite_entries(&db_path).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key, "legacy_key");
        assert_eq!(rows[0].content, "legacy_value");
        assert_eq!(rows[0].category, MemoryCategory::Daily);
    }

    #[tokio::test]
    async fn migration_renames_conflicting_key() {
        let source = TempDir::new().unwrap();
        let target = TempDir::new().unwrap();

        // Existing target memory
        let target_mem = SqliteMemory::new("test", target.path()).unwrap();
        target_mem
            .store("k", "new value", MemoryCategory::Core, None)
            .await
            .unwrap();

        // Source sqlite with conflicting key + different content
        let source_db_dir = source.path().join("memory");
        fs::create_dir_all(&source_db_dir).unwrap();
        let source_db = source_db_dir.join("brain.db");
        let conn = Connection::open(&source_db).unwrap();
        conn.execute_batch("CREATE TABLE memories (key TEXT, content TEXT, category TEXT);")
            .unwrap();
        conn.execute(
            "INSERT INTO memories (key, content, category) VALUES (?1, ?2, ?3)",
            params!["k", "old value", "core"],
        )
        .unwrap();

        let config = test_config(target.path());
        migrate_openclaw_memory(
            &config,
            Some(source.path().to_path_buf()),
            None,
            false,
            false,
        )
        .await
        .unwrap();

        let all = target_mem.list(None, None).await.unwrap();
        assert!(all.iter().any(|e| e.key == "k" && e.content == "new value"));
        assert!(
            all.iter()
                .any(|e| e.key.starts_with("k__openclaw_") && e.content == "old value")
        );
    }

    fn write_source_row(source: &Path, key: &str, content: &str) {
        let source_db_dir = source.join("memory");
        fs::create_dir_all(&source_db_dir).unwrap();
        let conn = Connection::open(source_db_dir.join("brain.db")).unwrap();
        conn.execute_batch("CREATE TABLE memories (key TEXT, content TEXT, category TEXT);")
            .unwrap();
        conn.execute(
            "INSERT INTO memories (key, content, category) VALUES (?1, ?2, ?3)",
            params![key, content, "core"],
        )
        .unwrap();
    }

    fn config_with_agents(workspace: &Path, aliases: &[&str]) -> Config {
        let mut config = test_config(workspace);
        for alias in aliases {
            config.agents.insert(
                (*alias).to_string(),
                zeroclaw_config::schema::AliasedAgentConfig::default(),
            );
        }
        config
    }

    #[tokio::test]
    async fn migration_imports_into_the_only_configured_agent() {
        let source = TempDir::new().unwrap();
        let target = TempDir::new().unwrap();
        write_source_row(source.path(), "pref", "prefers terse output");

        let config = config_with_agents(target.path(), &["alpha"]);
        migrate_openclaw_memory(
            &config,
            Some(source.path().to_path_buf()),
            None,
            false,
            false,
        )
        .await
        .unwrap();

        let target_mem = SqliteMemory::new("test", target.path()).unwrap();
        let alpha = target_mem.ensure_agent_uuid("alpha").await.unwrap();
        let entry = target_mem.get_for_agent("pref", &alpha).await.unwrap();
        assert_eq!(
            entry.map(|e| e.content).as_deref(),
            Some("prefers terse output")
        );
        let recalled = target_mem
            .recall_for_agents(&[alpha.as_str()], "terse", 10, None, None, None)
            .await
            .unwrap();
        assert_eq!(
            recalled.len(),
            1,
            "the configured agent must be able to recall the import"
        );
    }

    #[tokio::test]
    async fn migration_requires_agent_choice_when_several_are_configured() {
        let source = TempDir::new().unwrap();
        let target = TempDir::new().unwrap();
        write_source_row(source.path(), "pref", "prefers terse output");
        let config = config_with_agents(target.path(), &["beta", "alpha"]);

        let err = migrate_openclaw_memory(
            &config,
            Some(source.path().to_path_buf()),
            None,
            false,
            false,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("--agent"), "{err}");
        assert!(err.contains("alpha, beta"), "{err}");

        let err = migrate_openclaw_memory(
            &config,
            Some(source.path().to_path_buf()),
            Some("gamma".into()),
            false,
            false,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("'gamma' is not configured"), "{err}");

        migrate_openclaw_memory(
            &config,
            Some(source.path().to_path_buf()),
            Some("beta".into()),
            false,
            false,
        )
        .await
        .unwrap();

        let target_mem = SqliteMemory::new("test", target.path()).unwrap();
        let alpha = target_mem.ensure_agent_uuid("alpha").await.unwrap();
        let beta = target_mem.ensure_agent_uuid("beta").await.unwrap();
        assert!(
            target_mem
                .get_for_agent("pref", &beta)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            target_mem
                .get_for_agent("pref", &alpha)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn migration_rejects_target_agents_that_cannot_read_the_import() {
        use zeroclaw_config::multi_agent::MemoryBackendKind as AgentBackend;

        for (agent_backend, explicit) in [
            (AgentBackend::Markdown, true),
            (AgentBackend::Markdown, false),
            (AgentBackend::None, true),
            (AgentBackend::None, false),
        ] {
            for dry_run in [true, false] {
                let source = TempDir::new().unwrap();
                let target = TempDir::new().unwrap();
                write_source_row(source.path(), "pref", "prefers terse output");
                let mut config = config_with_agents(target.path(), &["alpha"]);
                config.agents.get_mut("alpha").unwrap().memory.backend = agent_backend;

                let err = migrate_openclaw_memory(
                    &config,
                    Some(source.path().to_path_buf()),
                    explicit.then(|| "alpha".to_string()),
                    dry_run,
                    false,
                )
                .await
                .expect_err("an agent outside the install-wide store must be rejected")
                .to_string();
                assert!(err.contains("alpha"), "{err}");
                assert!(
                    !target.path().join("memory").exists(),
                    "rejection must happen before backup or writes ({agent_backend:?}, dry_run={dry_run})"
                );
            }
        }
    }

    #[tokio::test]
    async fn dry_run_does_not_write() {
        let source = TempDir::new().unwrap();
        let target = TempDir::new().unwrap();
        let source_db_dir = source.path().join("memory");
        fs::create_dir_all(&source_db_dir).unwrap();

        let source_db = source_db_dir.join("brain.db");
        let conn = Connection::open(&source_db).unwrap();
        conn.execute_batch("CREATE TABLE memories (key TEXT, content TEXT, category TEXT);")
            .unwrap();
        conn.execute(
            "INSERT INTO memories (key, content, category) VALUES (?1, ?2, ?3)",
            params!["dry", "run", "core"],
        )
        .unwrap();

        let config = test_config(target.path());
        migrate_openclaw_memory(
            &config,
            Some(source.path().to_path_buf()),
            None,
            true,
            false,
        )
        .await
        .unwrap();

        let target_mem = SqliteMemory::new("test", target.path()).unwrap();
        assert_eq!(target_mem.count().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn migration_reindex_uses_same_dotted_sqlite_backend_as_import() {
        let source = TempDir::new().unwrap();
        let target = TempDir::new().unwrap();
        let source_db_dir = source.path().join("memory");
        fs::create_dir_all(&source_db_dir).unwrap();

        let source_db = source_db_dir.join("brain.db");
        let conn = Connection::open(&source_db).unwrap();
        conn.execute_batch("CREATE TABLE memories (key TEXT, content TEXT, category TEXT);")
            .unwrap();
        conn.execute(
            "INSERT INTO memories (key, content, category) VALUES (?1, ?2, ?3)",
            params!["reindex_key", "reindex searchable content", "core"],
        )
        .unwrap();

        let mut config = test_config(target.path());
        config.memory.backend = "sqlite.default".to_string();
        migrate_openclaw_memory(
            &config,
            Some(source.path().to_path_buf()),
            None,
            false,
            true,
        )
        .await
        .unwrap();

        let target_mem = SqliteMemory::new("test", target.path()).unwrap();
        let results = target_mem
            .recall("searchable", 10, None, None, None)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].key, "reindex_key");
    }

    #[tokio::test]
    async fn migration_without_reindex_never_calls_configured_embedding_endpoint() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let source = TempDir::new().unwrap();
        let target = TempDir::new().unwrap();
        let source_db_dir = source.path().join("memory");
        fs::create_dir_all(&source_db_dir).unwrap();
        let source_db = source_db_dir.join("brain.db");
        let conn = Connection::open(&source_db).unwrap();
        conn.execute_batch("CREATE TABLE memories (key TEXT, content TEXT, category TEXT);")
            .unwrap();
        conn.execute(
            "INSERT INTO memories (key, content, category) VALUES (?1, ?2, ?3)",
            params!["imported", "historical private content", "core"],
        )
        .unwrap();
        drop(conn);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&requests);
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server = zeroclaw_spawn::spawn!(async move {
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    accepted = listener.accept() => {
                        let (mut stream, _) = accepted.unwrap();
                        observed.fetch_add(1, Ordering::SeqCst);
                        let mut request = [0u8; 4096];
                        let _ = stream.read(&mut request).await;
                        let body = r#"{"data":[{"embedding":[0.1,0.2],"index":0}]}"#;
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                    }
                }
            }
        });

        let mut config = test_config(target.path());
        config.memory.embedding_provider = format!("custom:http://{endpoint}");
        config.memory.embedding_model = "test-embedding-model".into();
        config.memory.embedding_dimensions = 2;
        migrate_openclaw_memory(
            &config,
            Some(source.path().to_path_buf()),
            None,
            false,
            false,
        )
        .await
        .unwrap();

        stop_tx.send(()).unwrap();
        server.await.unwrap();
        assert_eq!(
            requests.load(Ordering::SeqCst),
            0,
            "ordinary import must not call the configured embedding endpoint"
        );
        let imported = SqliteMemory::new("test", target.path()).unwrap();
        assert!(imported.get("imported").await.unwrap().is_some());
    }

    #[test]
    fn migration_target_rejects_none_backend() {
        let target = TempDir::new().unwrap();
        let mut config = test_config(target.path());
        config.memory.backend = "none".to_string();

        let err = target_memory_backend(&config)
            .err()
            .expect("backend=none should be rejected for migration target");
        assert!(err.to_string().contains("disables persistence"));
    }

    #[test]
    fn migration_target_rejects_qdrant_with_localized_operator_guidance() {
        let target = TempDir::new().unwrap();
        let mut config = test_config(target.path());
        config.memory.backend = "qdrant.default".to_string();

        let err = target_memory_backend(&config)
            .err()
            .expect("Qdrant is not a supported OpenClaw migration target");
        let expected =
            zeroclaw_i18n::get_required_cli_string("cli-migrate-openclaw-qdrant-unsupported");
        assert_eq!(err.to_string(), expected);
        assert!(!err.to_string().contains("create_memory_"));
    }

    // ── §7.1 / §7.2 Config backward compatibility & migration tests ──

    #[test]
    fn parse_category_handles_all_variants() {
        assert_eq!(parse_category("core"), MemoryCategory::Core);
        assert_eq!(parse_category("daily"), MemoryCategory::Daily);
        assert_eq!(parse_category("conversation"), MemoryCategory::Conversation);
        assert_eq!(parse_category(""), MemoryCategory::Core);
        assert_eq!(
            parse_category("custom_type"),
            MemoryCategory::Custom("custom_type".to_string())
        );
    }

    #[test]
    fn parse_category_case_insensitive() {
        assert_eq!(parse_category("CORE"), MemoryCategory::Core);
        assert_eq!(parse_category("Daily"), MemoryCategory::Daily);
        assert_eq!(parse_category("CONVERSATION"), MemoryCategory::Conversation);
    }

    #[test]
    fn normalize_key_handles_empty_string() {
        let key = normalize_key("", 42);
        assert_eq!(key, "openclaw_42");
    }

    #[test]
    fn normalize_key_trims_whitespace() {
        let key = normalize_key("  my_key  ", 0);
        assert_eq!(key, "my_key");
    }

    #[test]
    fn parse_structured_markdown_rejects_empty_key() {
        assert!(parse_structured_memory_line("****:value").is_none());
    }

    #[test]
    fn parse_structured_markdown_rejects_empty_value() {
        assert!(parse_structured_memory_line("**key**:").is_none());
    }

    #[test]
    fn parse_structured_markdown_rejects_no_stars() {
        assert!(parse_structured_memory_line("key: value").is_none());
    }

    #[tokio::test]
    async fn migration_skips_empty_content() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("brain.db");
        let conn = Connection::open(&db_path).unwrap();

        conn.execute_batch("CREATE TABLE memories (key TEXT, content TEXT, category TEXT);")
            .unwrap();
        conn.execute(
            "INSERT INTO memories (key, content, category) VALUES (?1, ?2, ?3)",
            params!["empty_key", "   ", "core"],
        )
        .unwrap();

        let rows = read_openclaw_sqlite_entries(&db_path).unwrap();
        assert_eq!(
            rows.len(),
            0,
            "entries with empty/whitespace content must be skipped"
        );
    }

    #[test]
    fn backup_creates_timestamped_directory() {
        let tmp = TempDir::new().unwrap();
        let mem_dir = tmp.path().join("memory");
        std::fs::create_dir_all(&mem_dir).unwrap();

        // Create a brain.db to back up
        let db_path = mem_dir.join("brain.db");
        std::fs::write(&db_path, "fake db content").unwrap();

        let result = backup_target_memory(tmp.path()).unwrap();
        assert!(
            result.is_some(),
            "backup should be created when files exist"
        );

        let backup_dir = result.unwrap();
        assert!(backup_dir.exists());
        assert!(
            backup_dir.to_string_lossy().contains("openclaw-"),
            "backup dir must contain openclaw- prefix"
        );
    }

    #[test]
    fn backup_returns_none_when_no_files() {
        let tmp = TempDir::new().unwrap();
        let result = backup_target_memory(tmp.path()).unwrap();
        assert!(
            result.is_none(),
            "backup should return None when no files to backup"
        );
    }
}
