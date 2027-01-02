use super::traits::{Memory, MemoryCategory};
use super::{
    MemoryBackendKind, backend_kind_from_dotted, classify_memory_backend,
    create_memory_for_migration, create_memory_from_config, validate_memory_backend_reference,
};
use crate::config::Config;
use anyhow::{Result, bail};
use console::style;
#[cfg(feature = "agent-runtime")]
use zeroclaw_runtime::i18n;

/// Resolve a `cli-*` Fluent key for memory CLI output. Under `agent-runtime`
/// (default, and what CI/release build) this routes through Fluent; without it
/// the runtime i18n crate is absent, so the English `fallback` is used.
#[allow(unused_variables)]
fn mt(key: &str, fallback: &str) -> String {
    #[cfg(feature = "agent-runtime")]
    {
        i18n::get_required_cli_string(key)
    }
    #[cfg(not(feature = "agent-runtime"))]
    {
        fallback.to_string() // i18n-exempt: English fallback when Fluent (agent-runtime) is disabled
    }
}

/// `mt` with `{$name}` arguments.
#[allow(unused_variables)]
fn mt_args(key: &str, args: &[(&str, &str)], fallback: &str) -> String {
    #[cfg(feature = "agent-runtime")]
    {
        i18n::get_required_cli_string_with_args(key, args)
    }
    #[cfg(not(feature = "agent-runtime"))]
    {
        fallback.to_string() // i18n-exempt: English fallback when Fluent (agent-runtime) is disabled
    }
}

/// Handle `zeroclaw memory <subcommand>` CLI commands.
pub async fn handle_command(command: crate::MemoryCommands, config: &Config) -> Result<()> {
    match command {
        crate::MemoryCommands::Status | crate::MemoryCommands::Health => {
            if config.memory.backend.trim() == "hindsight" {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &super::hindsight::runtime::status(config).await?
                    )?
                );
                Ok(())
            } else {
                handle_stats(config).await
            }
        }
        crate::MemoryCommands::Setup => {
            super::hindsight::runtime::setup(config)?;
            println!(
                "{}",
                mt(
                    "cli-hindsight-setup-complete",
                    "Protected Hindsight profile written. Provision the pinned runtime and cached models before startup."
                )
            );
            Ok(())
        }
        crate::MemoryCommands::Drain { .. }
        | crate::MemoryCommands::Pause
        | crate::MemoryCommands::Resume => {
            use super::hindsight::retention::Control;
            anyhow::ensure!(
                config.memory.backend == "hindsight",
                "{}",
                mt(
                    "cli-hindsight-required",
                    "Hindsight must be the selected memory backend."
                )
            );
            let control = match command {
                crate::MemoryCommands::Drain { minutes } => Control::Draining {
                    until: chrono::Utc::now().timestamp() + minutes.clamp(1, 1440) * 60,
                },
                crate::MemoryCommands::Pause => Control::Paused,
                _ => Control::Automatic,
            };
            let ledger = super::hindsight::ledger::Ledger::open(&config.data_dir)?;
            ledger.set_retention_control(&control)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&super::hindsight::retention::status(
                    &config.memory.hindsight.retention,
                    &ledger
                )?)?
            );
            Ok(())
        }
        crate::MemoryCommands::RetryPending => {
            anyhow::ensure!(
                config.memory.backend.trim() == "hindsight",
                "{}",
                mt(
                    "cli-hindsight-required",
                    "Hindsight must be the selected memory backend."
                )
            );
            let count =
                super::hindsight::ledger::Ledger::open(&config.data_dir)?.retry_pending()?;
            println!(
                "{}",
                mt_args(
                    "cli-hindsight-retry-count",
                    &[("count", &count.to_string())],
                    "Unfinished Hindsight deliveries scheduled for reconciliation."
                )
            );
            Ok(())
        }
        crate::MemoryCommands::List {
            agent,
            category,
            session,
            limit,
            offset,
        } => handle_list(config, category, session, limit, offset, agent.as_deref()).await,
        crate::MemoryCommands::Get { key, agent } => {
            handle_get(config, &key, agent.as_deref()).await
        }
        crate::MemoryCommands::Stats => handle_stats(config).await,
        crate::MemoryCommands::Clear {
            key,
            category,
            yes,
            agent,
        } => handle_clear(config, key, category, yes, agent.as_deref()).await,
        crate::MemoryCommands::Reindex => handle_reindex(config).await,
    }
}

fn create_memory_with_embedder(config: &Config) -> Result<Box<dyn Memory>> {
    validate_memory_backend_reference(&config.memory.backend)?;
    let backend = backend_kind_from_dotted(&config.memory.backend);
    if matches!(classify_memory_backend(&backend), MemoryBackendKind::None) {
        bail!("Memory backend is 'none' (disabled). No entries to manage.");
    }
    create_memory_from_config(config, None)
}

async fn handle_reindex(config: &Config) -> Result<()> {
    let mem = create_memory_with_embedder(config)?;
    println!(
        "{} {}",
        style("→").cyan(),
        mt("cli-memory-reindexing", "Reindexing memory backend...")
    );
    let count = mem.reindex().await?;
    if count == 0 {
        println!(
            "{}",
            mt("cli-memory-reindex-zero", "Re-embedded 0 entries.")
        );
    } else {
        println!(
            "{} FTS rebuilt. Re-embedded {count} {}.",
            style("✓").green(),
            if count == 1 { "entry" } else { "entries" }
        );
    }
    Ok(())
}

fn create_cli_memory(config: &Config) -> Result<Box<dyn Memory>> {
    use zeroclaw_config::multi_agent::MemoryBackendKind as AgentBackend;

    validate_memory_backend_reference(&config.memory.backend)?;

    let backend = classify_memory_backend(&backend_kind_from_dotted(&config.memory.backend));
    if backend == MemoryBackendKind::None {
        bail!("Memory backend is 'none' (disabled). No entries to manage.");
    }

    // Markdown lives in the agent workspace. Keep the operator read policy
    // and never choose between agents on a command with no agent selector.
    if backend == MemoryBackendKind::Markdown
        && config.agents.len() == 1
        && let Some(alias) = config.resolved_runtime_agent_alias()
        && let Some(agent) = config.agent(alias)
        && agent.enabled
        && agent.memory.backend == AgentBackend::Markdown
    {
        let mut local = config.clone();
        local.data_dir = config.agent_workspace_dir(alias);
        return create_memory_for_migration(&local);
    }
    create_memory_for_migration(config)
}

async fn scoped_cli_memory(
    config: &Config,
    agent: Option<&str>,
) -> Result<std::sync::Arc<dyn Memory>> {
    if config.memory.backend != "hindsight" && agent.is_none() {
        return Ok(std::sync::Arc::from(create_cli_memory(config)?));
    }
    let alias = agent.ok_or_else(|| {
        anyhow::Error::msg(mt(
            "cli-hindsight-agent-required",
            "Select an agent with --agent.",
        ))
    })?;
    anyhow::ensure!(
        config.agent(alias).is_some_and(|a| a.enabled),
        "{}",
        mt(
            "cli-hindsight-agent-unavailable",
            "The selected memory agent is unavailable."
        )
    );
    let live = zeroclaw_config::live::LiveConfig::new(config.clone());
    let memory = Box::pin(zeroclaw_memory::create_memory_for_agent_live(
        &live.handle(),
        alias,
        None,
    ))
    .await?;
    if config.memory.backend == "hindsight" {
        let scope = zeroclaw_api::memory_traits::PrincipalScope::new(
            zeroclaw_api::principal::PrincipalId::SHARED_OPERATOR,
        )
        .with_agent(Some(alias.into()));
        Ok(std::sync::Arc::new(
            zeroclaw_memory::principal_plane::PrincipalPlaneMemory::new(memory, scope),
        ))
    } else {
        Ok(memory)
    }
}

async fn handle_list(
    config: &Config,
    category: Option<String>,
    session: Option<String>,
    limit: usize,
    offset: usize,
    agent: Option<&str>,
) -> Result<()> {
    let mem = scoped_cli_memory(config, agent).await?;
    let cat = category.as_deref().map(parse_category);
    let entries = mem.list(cat.as_ref(), session.as_deref()).await?;

    if entries.is_empty() {
        println!("{}", mt("cli-memory-none", "No memory entries found."));
        return Ok(());
    }

    let total = entries.len();
    let page: Vec<_> = entries.into_iter().skip(offset).take(limit).collect();

    if page.is_empty() {
        println!(
            "{}",
            mt_args(
                "cli-memory-none-at-offset",
                &[
                    ("offset", &offset.to_string()),
                    ("total", &total.to_string())
                ],
                "No entries at offset"
            )
        );
        return Ok(());
    }

    println!(
        "Memory entries ({total} total, showing {}-{}):\n",
        offset + 1,
        offset + page.len(),
    );

    for entry in &page {
        println!(
            "- {} [{}]",
            style(&entry.key).white().bold(),
            entry.category,
        );
        println!("    {}", truncate_content(&entry.content, 80));
    }

    if offset + page.len() < total {
        println!(
            "\n{}",
            mt_args(
                "cli-memory-next-page",
                &[("offset", &(offset + limit).to_string())],
                "Use --offset to see the next page"
            )
        );
    }

    Ok(())
}

async fn handle_get(config: &Config, key: &str, agent: Option<&str>) -> Result<()> {
    let mem = scoped_cli_memory(config, agent).await?;

    // Try exact match first.
    if let Some(entry) = mem.get(key).await? {
        print_entry(&entry);
        return Ok(());
    }

    // Fall back to prefix match so users can copy partial keys from `list`.
    let all = mem.list(None, None).await?;
    let matches: Vec<_> = all.iter().filter(|e| e.key.starts_with(key)).collect();

    match matches.len() {
        0 => println!(
            "{}",
            mt_args(
                "cli-memory-key-not-found",
                &[("key", key)],
                "No memory entry found for key"
            )
        ),
        1 => print_entry(matches[0]),
        n => {
            println!(
                "{}\n",
                mt_args(
                    "cli-memory-prefix-matched",
                    &[("key", key), ("n", &n.to_string())],
                    "Prefix matched entries"
                )
            );
            for entry in matches {
                println!(
                    "- {} [{}]",
                    style(&entry.key).white().bold(),
                    entry.category
                );
            }
            println!(
                "\n{}",
                mt(
                    "cli-memory-narrow-prefix",
                    "Specify a longer prefix to narrow the match."
                )
            );
        }
    }

    Ok(())
}

fn print_entry(entry: &super::traits::MemoryEntry) {
    println!(
        "{}",
        mt_args(
            "cli-memory-key",
            &[("value", &style(&entry.key).white().bold().to_string())],
            "Key"
        )
    );
    println!(
        "{}",
        mt_args(
            "cli-memory-category",
            &[("value", &entry.category.to_string())],
            "Category"
        )
    );
    println!(
        "{}",
        mt_args(
            "cli-memory-timestamp",
            &[("value", &entry.timestamp.to_string())],
            "Timestamp"
        )
    );
    if let Some(sid) = &entry.session_id {
        println!(
            "{}",
            mt_args("cli-memory-session", &[("value", sid)], "Session")
        );
    }
    println!("\n{}", entry.content);
}

async fn handle_stats(config: &Config) -> Result<()> {
    if config.memory.backend == "hindsight" {
        println!(
            "{}",
            serde_json::to_string_pretty(&super::hindsight::runtime::status(config).await?)?
        );
        return Ok(());
    }
    let mem = create_cli_memory(config)?;
    let healthy = mem.health_check().await;
    let total = mem.count().await.unwrap_or(0);

    println!("{}\n", mt("cli-memory-stats-header", "Memory Statistics:"));
    println!(
        "{}",
        mt_args(
            "cli-memory-backend",
            &[("value", &style(mem.name()).white().bold().to_string())],
            "Backend"
        )
    );
    println!(
        "  Health:   {}",
        if healthy {
            style("healthy").green().bold().to_string()
        } else {
            style("unhealthy").yellow().bold().to_string()
        }
    );
    println!(
        "{}",
        mt_args(
            "cli-memory-total",
            &[("value", &total.to_string())],
            "Total"
        )
    );

    let all = mem.list(None, None).await.unwrap_or_default();
    if !all.is_empty() {
        let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for entry in &all {
            *counts.entry(entry.category.to_string()).or_default() += 1;
        }

        println!("\n{}", mt("cli-memory-by-category", "  By category:"));
        let mut sorted: Vec<_> = counts.into_iter().collect();
        sorted.sort_by_key(|entry| std::cmp::Reverse(entry.1));
        for (cat, count) in sorted {
            println!("    {cat:<20} {count}");
        }
    }

    Ok(())
}

fn unsupported_clear_backend_message(backend: &str) -> String {
    #[cfg(feature = "agent-runtime")]
    {
        i18n::get_required_cli_string_with_args(
            "cli-memory-clear-unsupported-backend",
            &[("backend", backend)],
        )
    }

    #[cfg(not(feature = "agent-runtime"))]
    {
        format!(
            "memory clear is unsupported for append-only backend '{backend}'; switch to a deletable backend (sqlite or postgres)"
        )
    }
}

async fn handle_clear(
    config: &Config,
    key: Option<String>,
    category: Option<String>,
    yes: bool,
    agent: Option<&str>,
) -> Result<()> {
    let backend = backend_kind_from_dotted(&config.memory.backend);
    if matches!(
        classify_memory_backend(&backend),
        MemoryBackendKind::Markdown | MemoryBackendKind::Qdrant
    ) {
        bail!(unsupported_clear_backend_message(&backend));
    }
    if key.is_some() && category.is_some() {
        bail!(mt(
            "cli-memory-clear-conflicting-filters",
            "--key and --category cannot be combined. Use only one filter.",
        ));
    }

    let mem = scoped_cli_memory(config, agent).await?;

    // Single-key deletion (exact or prefix match).
    if let Some(key) = key {
        return handle_clear_key(&*mem, &key, yes).await;
    }

    // Batch deletion by category (or all).
    let cat = category.as_deref().map(parse_category);
    let entries = mem.list(cat.as_ref(), None).await?;

    if entries.is_empty() {
        println!("{}", mt("cli-memory-none-to-clear", "No entries to clear."));
        return Ok(());
    }

    let scope = category.as_deref().unwrap_or("all categories");
    println!(
        "{}",
        mt_args(
            "cli-memory-found-in-scope",
            &[("count", &entries.len().to_string()), ("scope", scope)],
            "Found entries"
        )
    );

    if !yes {
        let confirmed = dialoguer::Confirm::new()
            .with_prompt(format!("  Delete {} entries?", entries.len()))
            .default(false)
            .interact()?;
        if !confirmed {
            println!("{}", mt("cli-memory-aborted", "Aborted."));
            return Ok(());
        }
    }

    let targets: Vec<(&str, &str)> = entries
        .iter()
        .map(|entry| {
            entry
                .agent_id
                .as_deref()
                .map(|agent| (entry.key.as_str(), agent))
                .ok_or_else(|| {
                    anyhow::Error::msg(mt_args(
                        "cli-memory-entry-unattributed",
                        &[("key", &entry.key)],
                        "Cannot clear memory entry: it has no agent attribution.",
                    ))
                })
        })
        .collect::<Result<_>>()?;

    let mut deleted = 0usize;
    for (key, agent_id) in targets {
        if mem.forget_for_agent(key, agent_id).await? {
            deleted += 1;
        }
    }

    println!(
        "{} Cleared {deleted}/{} entries.",
        style("✓").green().bold(),
        entries.len(),
    );

    Ok(())
}

/// Delete a single entry by exact key or prefix match.
async fn handle_clear_key(mem: &dyn Memory, key: &str, yes: bool) -> Result<()> {
    let all = mem.list(None, None).await?;
    let exact: Vec<_> = all.iter().filter(|entry| entry.key == key).collect();
    let target = if exact.is_empty() {
        // `list` hides superseded rows while `get` still returns them. Let an
        // exact hidden key block a prefix fallback so clearing `plan` cannot
        // delete an active `plan-new` row.
        if let Some(hidden) = mem.get(key).await?
            && hidden.key == key
        {
            bail!(mt_args(
                "cli-memory-key-hidden",
                &[("key", key)],
                "Key exists but has no active rows; refusing to match a prefix. Nothing was deleted."
            ));
        }
        let matches: Vec<_> = all
            .iter()
            .filter(|entry| entry.key.starts_with(key))
            .collect();
        match matches.len() {
            0 => {
                println!(
                    "{}",
                    mt_args(
                        "cli-memory-key-not-found",
                        &[("key", key)],
                        "No memory entry found for key"
                    )
                );
                return Ok(());
            }
            1 => matches[0],
            n => {
                println!(
                    "{}\n",
                    mt_args(
                        "cli-memory-prefix-matched",
                        &[("key", key), ("n", &n.to_string())],
                        "Prefix matched entries"
                    )
                );
                for entry in matches {
                    println!(
                        "- {} [{}]",
                        style(&entry.key).white().bold(),
                        entry.category
                    );
                }
                println!(
                    "\n{}",
                    mt(
                        "cli-memory-narrow-prefix",
                        "Specify a longer prefix to narrow the match."
                    )
                );
                return Ok(());
            }
        }
    } else if exact.len() > 1 {
        bail!(mt_args(
            "cli-memory-key-ambiguous",
            &[("key", key), ("n", &exact.len().to_string())],
            "Key exists for multiple agents; refusing to delete it without an agent selector. Nothing was deleted."
        ));
    } else {
        exact[0]
    };

    let agent_id = target.agent_id.as_deref().ok_or_else(|| {
        anyhow::Error::msg(mt_args(
            "cli-memory-entry-unattributed",
            &[("key", &target.key)],
            "Cannot clear memory entry: it has no agent attribution.",
        ))
    })?;

    if !yes {
        let confirmed = dialoguer::Confirm::new()
            .with_prompt(format!("  Delete '{}'?", target.key))
            .default(false)
            .interact()?;
        if !confirmed {
            println!("{}", mt("cli-memory-aborted", "Aborted."));
            return Ok(());
        }
    }

    if mem.forget_for_agent(&target.key, agent_id).await? {
        println!(
            "{} {}",
            style("✓").green().bold(),
            mt_args(
                "cli-memory-deleted-key",
                &[("key", &target.key)],
                "Deleted key"
            )
        );
    }

    Ok(())
}

fn parse_category(s: &str) -> MemoryCategory {
    match s.trim().to_ascii_lowercase().as_str() {
        "core" => MemoryCategory::Core,
        "daily" => MemoryCategory::Daily,
        "conversation" => MemoryCategory::Conversation,
        other => MemoryCategory::Custom(other.to_string()),
    }
}

fn truncate_content(s: &str, max_len: usize) -> String {
    let line = s.lines().next().unwrap_or(s);
    if line.len() <= max_len {
        return line.to_string();
    }
    let truncated: String = line.chars().take(max_len.saturating_sub(3)).collect();
    format!("{truncated}...")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn cli_memory_rejects_blank_backend_instead_of_reporting_none() {
        let tmp = TempDir::new().unwrap();
        for raw in ["", "   "] {
            let mut config = Config::default();
            config.data_dir = tmp.path().to_path_buf();
            config.memory.backend = raw.into();
            for (path, result) in [
                ("create_cli_memory", create_cli_memory(&config)),
                (
                    "create_memory_with_embedder",
                    create_memory_with_embedder(&config),
                ),
            ] {
                let msg = match result {
                    Ok(_) => panic!("{path}: blank backend {raw:?} must not construct"),
                    Err(err) => err.to_string(),
                };
                assert!(msg.contains("blank"), "{path} {raw:?}: {msg}");
            }
        }
    }

    fn markdown_config(tmp: &TempDir, alias: &str) -> Config {
        let mut config = Config::default();
        config.config_path = tmp.path().join("config.toml");
        config.data_dir = tmp.path().join("data");
        config.memory.backend = "markdown".into();
        config.memory.hygiene_enabled = false;
        config.agents.clear();
        let agent = config.agents.entry(alias.into()).or_default();
        agent.memory.backend = zeroclaw_config::multi_agent::MemoryBackendKind::Markdown;
        config
    }

    #[tokio::test]
    async fn markdown_queries_read_the_only_agents_workspace() -> Result<()> {
        use crate::MemoryCommands;

        let tmp = TempDir::new()?;
        let config = markdown_config(&tmp, "default");
        let agent = zeroclaw_memory::create_memory_for_agent(&config, "default", None).await?;
        agent
            .store("plan", "agent note", MemoryCategory::Core, None)
            .await?;
        let stored = agent.list(None, None).await?;
        assert_eq!(stored.len(), 1);
        assert!(stored[0].content.contains("agent note"));

        let list = || MemoryCommands::List {
            agent: None,
            category: None,
            session: None,
            limit: 10,
            offset: 0,
        };
        handle_command(list(), &config).await?;
        let before = create_cli_memory(&config)?.list(None, None).await?;

        // The install-wide file has the same first key and a different count.
        std::fs::create_dir_all(&config.data_dir)?;
        std::fs::write(
            config.data_dir.join("MEMORY.md"),
            "- **plan**: other\n- extra\n",
        )?;
        handle_command(list(), &config).await?;
        let key = stored[0].key.clone();
        handle_command(
            MemoryCommands::Get {
                agent: None,
                key: key.clone(),
            },
            &config,
        )
        .await?;
        handle_command(MemoryCommands::Stats, &config).await?;

        let cli = create_cli_memory(&config)?;
        let after = cli.list(None, None).await?;
        for entries in [before, after] {
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].content, stored[0].content);
        }
        assert_eq!(cli.get(&key).await?.unwrap().content, stored[0].content);
        assert_eq!(cli.count().await?, 1);
        assert_eq!(create_memory_for_migration(&config)?.count().await?, 2);
        Ok(())
    }

    #[tokio::test]
    async fn markdown_queries_respect_custom_paths_and_agent_isolation() -> Result<()> {
        let tmp = TempDir::new()?;
        let mut config = markdown_config(&tmp, "solo");
        config.memory.backend = "markdown.default".into();
        let custom = tmp.path().join("custom");
        config.agents.get_mut("solo").unwrap().workspace.path = Some(custom.clone());
        std::fs::create_dir_all(&custom)?;
        std::fs::write(custom.join("MEMORY.md"), "- custom note\n")?;
        let entries = create_cli_memory(&config)?.list(None, None).await?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "custom note");

        let agent = config.agents.entry("default".into()).or_default();
        agent.memory.backend = zeroclaw_config::multi_agent::MemoryBackendKind::Markdown;
        let sibling = config.agent_workspace_dir("default");
        std::fs::create_dir_all(&sibling)?;
        std::fs::write(sibling.join("MEMORY.md"), "- sibling note\n")?;
        assert_eq!(create_cli_memory(&config)?.count().await?, 0);

        config.agents.remove("solo");
        config.agents.get_mut("default").unwrap().enabled = false;
        assert_eq!(create_cli_memory(&config)?.count().await?, 0);
        Ok(())
    }

    #[cfg(feature = "agent-runtime")]
    #[tokio::test]
    async fn list_does_not_run_hygiene_on_retention_protected_row() {
        use rusqlite::params;
        use zeroclaw_memory::SqliteMemory;

        let tmp = TempDir::new().unwrap();
        let mut config = Config::default();
        config.data_dir = tmp.path().to_path_buf();
        config.memory.backend = "sqlite".into();
        config.memory.hygiene_enabled = true;
        config.memory.conversation_retention_days = 30;
        config
            .memory
            .policy
            .retention_days_by_category
            .insert("conversation".into(), 0);

        let seed = SqliteMemory::new("sqlite", tmp.path()).unwrap();
        seed.store(
            "protected",
            "an old conversation",
            MemoryCategory::Conversation,
            None,
        )
        .await
        .unwrap();
        drop(seed);
        let db_path = tmp.path().join("memory/brain.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE memories SET updated_at = ?1 WHERE key = ?2",
            params!["2020-01-01T00:00:00+00:00", "protected"],
        )
        .unwrap();
        drop(conn);

        handle_list(&config, None, None, 10, 0, None).await.unwrap();

        let reopened = SqliteMemory::new("sqlite", tmp.path()).unwrap();
        assert!(reopened.get("protected").await.unwrap().is_some());
        assert!(
            !tmp.path().join("state/memory_hygiene_state.json").exists(),
            "CLI inspection must not start runtime hygiene"
        );
    }

    #[test]
    fn parse_category_known_variants() {
        assert_eq!(parse_category("core"), MemoryCategory::Core);
        assert_eq!(parse_category("daily"), MemoryCategory::Daily);
        assert_eq!(parse_category("conversation"), MemoryCategory::Conversation);
        assert_eq!(parse_category("CORE"), MemoryCategory::Core);
        assert_eq!(parse_category("  Daily  "), MemoryCategory::Daily);
    }

    #[test]
    fn parse_category_custom_fallback() {
        assert_eq!(
            parse_category("project_notes"),
            MemoryCategory::Custom("project_notes".into())
        );
    }

    #[test]
    fn truncate_content_short_text_unchanged() {
        assert_eq!(truncate_content("hello", 10), "hello");
    }

    #[test]
    fn truncate_content_long_text_truncated() {
        let result = truncate_content("this is a very long string", 10);
        assert!(result.ends_with("..."));
        assert!(result.chars().count() <= 10);
    }

    #[test]
    fn truncate_content_multiline_uses_first_line() {
        assert_eq!(truncate_content("first\nsecond", 20), "first");
    }

    #[test]
    fn truncate_content_empty_string() {
        assert_eq!(truncate_content("", 10), "");
    }

    #[cfg(feature = "agent-runtime")]
    async fn assert_conflicting_clear_is_rejected(key: &str) -> Result<()> {
        let tmp = TempDir::new()?;
        let db = zeroclaw_memory::SqliteMemory::new("sqlite", tmp.path())?;
        db.store("plan", "daily note", MemoryCategory::Daily, None)
            .await?;
        let mut config = Box::<Config>::default();
        config.data_dir = tmp.path().to_path_buf();
        config.memory.backend = "sqlite".into();

        let result = handle_clear(&config, Some(key.into()), Some("core".into()), true, None).await;
        assert!(db.get("plan").await?.is_some());
        let message = result.unwrap_err().to_string();
        assert!(message.contains("--key") && message.contains("--category"));
        Ok(())
    }

    #[cfg(feature = "agent-runtime")]
    #[tokio::test]
    async fn clear_rejects_key_and_category_for_exact_match() -> Result<()> {
        assert_conflicting_clear_is_rejected("plan").await
    }

    #[cfg(feature = "agent-runtime")]
    #[tokio::test]
    async fn clear_rejects_key_and_category_for_prefix_match() -> Result<()> {
        assert_conflicting_clear_is_rejected("pla").await
    }

    #[tokio::test]
    async fn clear_by_category_keeps_peer_agent_rows_sharing_the_key() -> Result<()> {
        use zeroclaw_memory::SqliteMemory;

        let tmp = TempDir::new()?;
        let db = SqliteMemory::new("sqlite", tmp.path())?;
        let peer = db.ensure_agent_uuid("peer").await?;
        db.store("plan", "main", MemoryCategory::Core, None).await?;
        db.store_with_agent(
            "plan",
            "peer",
            MemoryCategory::Daily,
            None,
            None,
            None,
            Some(&peer),
        )
        .await?;

        let mut config = Config::default();
        config.data_dir = tmp.path().to_path_buf();
        config.memory.backend = "sqlite".into();

        handle_clear(&config, None, Some("core".into()), true, None).await?;

        assert_eq!(db.count().await?, 1);
        assert!(db.get_for_agent("plan", &peer).await?.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn clear_by_ambiguous_key_refuses_without_deleting() -> Result<()> {
        use zeroclaw_memory::SqliteMemory;

        let tmp = TempDir::new()?;
        let db = SqliteMemory::new("sqlite", tmp.path())?;
        let peer = db.ensure_agent_uuid("peer").await?;
        db.store("plan", "main", MemoryCategory::Core, None).await?;
        db.store_with_agent(
            "plan",
            "peer",
            MemoryCategory::Daily,
            None,
            None,
            None,
            Some(&peer),
        )
        .await?;

        let mut config = Config::default();
        config.data_dir = tmp.path().to_path_buf();
        config.memory.backend = "sqlite".into();

        let error = handle_clear(&config, Some("plan".into()), None, true, None)
            .await
            .expect_err("ambiguous key must be refused");
        assert!(
            error.to_string().contains("plan"),
            "error should name the key: {error}"
        );
        assert_eq!(db.count().await?, 2);
        assert!(db.get_for_agent("plan", &peer).await?.is_some());
        Ok(())
    }

    #[cfg(feature = "agent-runtime")]
    #[tokio::test]
    async fn clear_by_superseded_key_refuses_before_prefix_match() -> Result<()> {
        use zeroclaw_memory::SqliteMemory;

        let tmp = TempDir::new()?;
        let db = SqliteMemory::new("sqlite", tmp.path())?;
        db.store("plan", "old", MemoryCategory::Core, None).await?;
        db.store("plan-new", "active", MemoryCategory::Core, None)
            .await?;
        drop(db);

        let conn = rusqlite::Connection::open(tmp.path().join("memory/brain.db"))?;
        conn.execute(
            "UPDATE memories SET superseded_by = 'replacement' WHERE key = 'plan'",
            [],
        )?;
        drop(conn);

        let mut config = Config::default();
        config.data_dir = tmp.path().to_path_buf();
        config.memory.backend = "sqlite".into();

        let error = handle_clear(&config, Some("plan".into()), None, true, None)
            .await
            .expect_err("hidden exact key must not fall through to prefix match");
        assert!(error.to_string().contains("plan"), "got: {error}");

        let db = SqliteMemory::new("sqlite", tmp.path())?;
        assert!(db.get("plan").await?.is_some());
        assert!(db.get("plan-new").await?.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn clear_rejects_append_only_markdown_backend() {
        let tmp = TempDir::new().unwrap();
        let mut config = Config::default();
        config.data_dir = tmp.path().to_path_buf();
        config.memory.backend = "markdown".into();

        let err = handle_command(
            crate::MemoryCommands::Clear {
                agent: None,
                key: None,
                category: None,
                yes: true,
            },
            &config,
        )
        .await
        .unwrap_err();

        let msg = err.to_string();
        // The backend name is interpolated verbatim into the (localized) error,
        // so assert on the locale-stable name rather than the translated prose.
        assert!(msg.contains("'markdown'"), "got: {msg}");
    }

    #[tokio::test]
    async fn clear_rejects_qdrant_backend_constructed_as_markdown() {
        let tmp = TempDir::new().unwrap();
        let mut config = Config::default();
        config.data_dir = tmp.path().to_path_buf();
        config.memory.backend = "qdrant".into();

        let err = handle_command(
            crate::MemoryCommands::Clear {
                agent: None,
                key: None,
                category: None,
                yes: true,
            },
            &config,
        )
        .await
        .unwrap_err();

        let msg = err.to_string();
        assert!(msg.contains("'qdrant'"), "got: {msg}");
    }

    #[tokio::test]
    async fn clear_rejects_dotted_qdrant_backend() {
        let tmp = TempDir::new().unwrap();
        let mut config = Config::default();
        config.data_dir = tmp.path().to_path_buf();
        config.memory.backend = "qdrant.default".into();

        let err = handle_command(
            crate::MemoryCommands::Clear {
                agent: None,
                key: None,
                category: None,
                yes: true,
            },
            &config,
        )
        .await
        .unwrap_err();

        let msg = err.to_string();
        assert!(msg.contains("'qdrant'"), "got: {msg}");
    }
}
