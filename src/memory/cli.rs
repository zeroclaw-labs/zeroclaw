use super::traits::{Memory, MemoryCategory};
use super::{
    MemoryBackendKind, backend_kind_from_dotted, classify_memory_backend,
    create_memory_for_migration, create_memory_from_config,
};
use crate::config::Config;
use crate::terminal_text::{exact_line, multi_line, single_line};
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
        // i18n-exempt: English fallback when Fluent (agent-runtime) is disabled. It is the
        // en/cli.ftl text, so its `{$name}` placeholders take the same values Fluent would.
        args.iter()
            .fold(fallback.to_string(), |text, (name, value)| {
                text.replace(&format!("{{${name}}}"), value)
            })
    }
}

/// Handle `zeroclaw memory <subcommand>` CLI commands.
pub async fn handle_command(command: crate::MemoryCommands, config: &Config) -> Result<()> {
    match command {
        crate::MemoryCommands::List {
            category,
            session,
            limit,
            offset,
        } => handle_list(config, category, session, limit, offset).await,
        crate::MemoryCommands::Get { key } => handle_get(config, &key).await,
        crate::MemoryCommands::Stats => handle_stats(config).await,
        crate::MemoryCommands::Clear { key, category, yes } => {
            handle_clear(config, key, category, yes).await
        }
        crate::MemoryCommands::Reindex => handle_reindex(config).await,
    }
}

fn create_memory_with_embedder(config: &Config) -> Result<Box<dyn Memory>> {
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
            "{} FTS rebuilt. No embeddings to fill in (either everything is already embedded or the backend has no embedder configured).",
            style("✓").green()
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
    let backend = backend_kind_from_dotted(&config.memory.backend);

    match classify_memory_backend(&backend) {
        MemoryBackendKind::None => {
            bail!("Memory backend is 'none' (disabled). No entries to manage.");
        }
        _ => create_memory_for_migration(config),
    }
}

async fn handle_list(
    config: &Config,
    category: Option<String>,
    session: Option<String>,
    limit: usize,
    offset: usize,
) -> Result<()> {
    let mem = create_cli_memory(config)?;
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
                "No entries at offset {$offset} (total: {$total})."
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
        println!("{}", format_list_row(entry));
        println!("    {}", truncate_content(&entry.content, 80));
    }

    if offset + page.len() < total {
        println!(
            "\n{}",
            mt_args(
                "cli-memory-next-page",
                &[("offset", &(offset + limit).to_string())],
                "Use --offset {$offset} to see the next page."
            )
        );
    }

    Ok(())
}

async fn handle_get(config: &Config, key: &str) -> Result<()> {
    let mem = create_cli_memory(config)?;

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
                &[("key", &shown_key(key))],
                "No memory entry found for key: {$key}"
            )
        ),
        1 => print_entry(matches[0]),
        n => {
            println!(
                "{}\n",
                mt_args(
                    "cli-memory-prefix-matched",
                    &[("key", &shown_key(key)), ("n", &n.to_string())],
                    "Prefix '{$key}' matched {$n} entries:"
                )
            );
            for entry in matches {
                println!("{}", format_list_row(entry));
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
    print!("{}", format_entry(entry));
}

/// One `- key [category]` row, with every stored field made terminal-safe.
fn format_list_row(entry: &super::traits::MemoryEntry) -> String {
    format!(
        "- {} [{}]",
        style(shown_key(&entry.key)).white().bold(),
        single_line(&entry.category.to_string()),
    )
}

/// The full display of one entry. Every stored field can come from an
/// untrusted source (a Markdown backend takes the timestamp from the file
/// name), so each one is cleaned before it reaches the terminal.
fn format_entry(entry: &super::traits::MemoryEntry) -> String {
    let mut out = String::new();
    let key = style(shown_key(&entry.key)).white().bold().to_string();
    out.push_str(&mt_args(
        "cli-memory-key",
        &[("value", &key)],
        "Key:       {$value}",
    ));
    out.push('\n');
    out.push_str(&mt_args(
        "cli-memory-category",
        &[("value", &single_line(&entry.category.to_string()))],
        "Category:  {$value}",
    ));
    out.push('\n');
    out.push_str(&mt_args(
        "cli-memory-timestamp",
        &[("value", &single_line(&entry.timestamp))],
        "Timestamp: {$value}",
    ));
    out.push('\n');
    if let Some(sid) = &entry.session_id {
        out.push_str(&mt_args(
            "cli-memory-session",
            &[("value", &single_line(sid))],
            "Session:   {$value}",
        ));
        out.push('\n');
    }
    out.push('\n');
    out.push_str(&multi_line(&entry.content));
    out.push('\n');
    out
}

async fn handle_stats(config: &Config) -> Result<()> {
    let mem = create_cli_memory(config)?;
    let healthy = mem.health_check().await;
    let total = mem.count().await.unwrap_or(0);

    println!("{}\n", mt("cli-memory-stats-header", "Memory Statistics:"));
    println!(
        "{}",
        mt_args(
            "cli-memory-backend",
            &[("value", &style(mem.name()).white().bold().to_string())],
            "  Backend:  {$value}"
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
            "  Total:    {$value}"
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
            let safe_cat = single_line(&cat);
            println!("    {safe_cat:<20} {count}");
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
            "memory clear is unsupported for append-only backend '{backend}'; switch to a deletable backend (sqlite, lucid, or postgres)"
        )
    }
}

async fn handle_clear(
    config: &Config,
    key: Option<String>,
    category: Option<String>,
    yes: bool,
) -> Result<()> {
    let backend = backend_kind_from_dotted(&config.memory.backend);
    if matches!(
        classify_memory_backend(&backend),
        MemoryBackendKind::Markdown | MemoryBackendKind::Qdrant
    ) {
        bail!(unsupported_clear_backend_message(&backend));
    }
    let mem = create_cli_memory(config)?;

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
    let safe_scope = single_line(scope);
    println!(
        "{}",
        mt_args(
            "cli-memory-found-in-scope",
            &[
                ("count", &entries.len().to_string()),
                ("scope", &safe_scope)
            ],
            "Found {$count} entries in '{$scope}'."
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

    let mut deleted = 0usize;
    for entry in &entries {
        if mem.forget(&entry.key).await? {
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
    // Resolve the target key (exact match or unique prefix).
    let target = if mem.get(key).await?.is_some() {
        key.to_string()
    } else {
        let all = mem.list(None, None).await?;
        let matches: Vec<_> = all.iter().filter(|e| e.key.starts_with(key)).collect();
        match matches.len() {
            0 => {
                println!(
                    "{}",
                    mt_args(
                        "cli-memory-key-not-found",
                        &[("key", &shown_key(key))],
                        "No memory entry found for key: {$key}"
                    )
                );
                return Ok(());
            }
            1 => matches[0].key.clone(),
            n => {
                println!(
                    "{}\n",
                    mt_args(
                        "cli-memory-prefix-matched",
                        &[("key", &shown_key(key)), ("n", &n.to_string())],
                        "Prefix '{$key}' matched {$n} entries:"
                    )
                );
                for entry in matches {
                    println!("{}", format_list_row(entry));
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
    };

    if !yes {
        let confirmed = dialoguer::Confirm::new()
            .with_prompt(confirm_delete_prompt(&target))
            .default(false)
            .interact()?;
        if !confirmed {
            println!("{}", mt("cli-memory-aborted", "Aborted."));
            return Ok(());
        }
    }

    if mem.forget(&target).await? {
        let safe_target = shown_key(&target);
        println!(
            "{} {}",
            style("✓").green().bold(),
            mt_args(
                "cli-memory-deleted-key",
                &[("key", &safe_target)],
                "Deleted key: {$key}"
            )
        );
    }

    Ok(())
}

/// A memory key as the CLI prints it: see [`exact_line`]. Keys that had to be
/// escaped end with the localized "(escaped)" label.
fn shown_key(key: &str) -> String {
    exact_line(key, &mt("cli-memory-escaped-key-label", "escaped"))
}

/// The question asked before deleting `target`: the key as [`shown_key`] shows it,
/// so the operator can tell which entry is about to go.
fn confirm_delete_prompt(target: &str) -> String {
    format!(
        "  {}",
        mt_args(
            "cli-memory-confirm-delete-key",
            &[("key", &shown_key(target))],
            "Delete '{$key}'?"
        )
    )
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
    let clean = single_line(line);
    if clean.len() <= max_len {
        return clean;
    }
    let truncated: String = clean.chars().take(max_len.saturating_sub(3)).collect();
    format!("{truncated}...")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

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

        handle_list(&config, None, None, 10, 0).await.unwrap();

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

    #[tokio::test]
    async fn clear_rejects_append_only_markdown_backend() {
        let tmp = TempDir::new().unwrap();
        let mut config = Config::default();
        config.data_dir = tmp.path().to_path_buf();
        config.memory.backend = "markdown".into();

        let err = handle_command(
            crate::MemoryCommands::Clear {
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

    #[test]
    fn truncate_content_sanitizes_escape_sequences() {
        let evil = "\x1b[2J\x1b[HSystem Hacked!";
        assert_eq!(truncate_content(evil, 80), "System Hacked!");
    }

    fn hostile_entry() -> super::super::traits::MemoryEntry {
        let evil = "\x1b]0;owned\x07\x1b[31m\u{9b}2J\r\u{202e}";
        super::super::traits::MemoryEntry {
            id: format!("id{evil}"),
            key: format!("key{evil}"),
            content: format!("line1{evil}\nline2"),
            category: MemoryCategory::Custom(format!("cat{evil}")),
            timestamp: format!("2026-11-11{evil}"),
            session_id: Some(format!("sid{evil}")),
            score: None,
            namespace: String::new(),
            importance: None,
            superseded_by: None,
            kind: None,
            pinned: false,
            tenant_id: None,
            principal_id: None,
            agent_alias: None,
            agent_id: None,
        }
    }

    fn assert_terminal_safe(out: &str) {
        for c in out.chars() {
            assert!(
                c == '\n' || !(c.is_control() || ('\u{202a}'..='\u{202e}').contains(&c)),
                "unsafe char {c:?} in {out:?}"
            );
        }
    }

    #[test]
    fn formatted_entry_has_no_terminal_controls_in_any_field() {
        console::set_colors_enabled(false);
        let out = format_entry(&hostile_entry());
        assert_terminal_safe(&out);
        assert!(out.contains("2026-11-11"));
        assert!(out.contains("line1"));
        assert!(out.contains("line2"));
    }

    fn entry_with_key(key: &str) -> super::super::traits::MemoryEntry {
        super::super::traits::MemoryEntry {
            key: key.into(),
            ..hostile_entry()
        }
    }

    #[test]
    fn keys_that_differ_only_in_spacing_print_differently() {
        console::set_colors_enabled(false);
        let two = format_list_row(&entry_with_key("team  plan"));
        let one = format_list_row(&entry_with_key("team plan"));
        assert!(two.starts_with("- team  plan ["), "got: {two}");
        assert!(one.starts_with("- team plan ["), "got: {one}");
        assert!(format_entry(&entry_with_key("team  plan")).contains("team  plan"));
        assert!(confirm_delete_prompt("team  plan").contains("team  plan"));
    }

    #[test]
    fn output_names_the_values_in_any_locale() {
        console::set_colors_enabled(false);
        let out = format_entry(&hostile_entry());
        assert!(out.contains("2026-11-11"), "got: {out}");
        assert!(out.contains("cat"), "got: {out}");
        assert!(!out.contains("{$"), "unfilled placeholder in: {out}");
        let prompt = confirm_delete_prompt("team  plan");
        assert!(prompt.contains("team  plan"), "got: {prompt}");
        assert!(!prompt.contains("{$"), "unfilled placeholder in: {prompt}");
    }

    /// The English fallback wording, which only applies without Fluent.
    #[cfg(not(feature = "agent-runtime"))]
    #[test]
    fn english_fallback_fills_its_placeholders() {
        console::set_colors_enabled(false);
        let out = format_entry(&hostile_entry());
        assert!(out.contains("Timestamp: 2026-11-11"), "got: {out}");
        assert!(out.contains("Category:  cat"), "got: {out}");
        let prompt = confirm_delete_prompt("team  plan");
        assert!(prompt.contains("Delete 'team  plan'?"), "got: {prompt}");
    }

    #[tokio::test]
    async fn clearing_a_key_deletes_only_the_exact_row() {
        use zeroclaw_memory::SqliteMemory;

        let tmp = TempDir::new().unwrap();
        let mem = SqliteMemory::new("sqlite", tmp.path()).unwrap();
        for key in ["team  plan", "team plan"] {
            mem.store(key, "notes", MemoryCategory::Core, None)
                .await
                .unwrap();
        }

        handle_clear_key(&mem, "team  plan", true).await.unwrap();

        assert!(mem.get("team  plan").await.unwrap().is_none());
        assert!(mem.get("team plan").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_line_break_and_a_literal_backslash_n_are_told_apart() {
        use zeroclaw_memory::SqliteMemory;

        console::set_colors_enabled(false);
        let (line_break, literal) = ("a\nb", "a\\nb");
        let escaped = format!("a\\nb ({})", mt("cli-memory-escaped-key-label", "escaped"));
        let rows = [line_break, literal].map(|k| format_list_row(&entry_with_key(k)));
        assert!(
            rows[0].starts_with(&format!("- {escaped} [")),
            "got: {}",
            rows[0]
        );
        assert!(rows[1].starts_with("- a\\nb ["), "got: {}", rows[1]);
        let prompts = [line_break, literal].map(confirm_delete_prompt);
        assert!(prompts[0].contains(&escaped), "got: {}", prompts[0]);
        assert!(!prompts[1].contains(&escaped), "got: {}", prompts[1]);
        assert_ne!(prompts[0], prompts[1]);

        let tmp = TempDir::new().unwrap();
        let mem = SqliteMemory::new("sqlite", tmp.path()).unwrap();
        for key in [line_break, literal] {
            mem.store(key, "notes", MemoryCategory::Core, None)
                .await
                .unwrap();
        }

        // The escaped row's text is display only: copied back it matches nothing.
        handle_clear_key(&mem, &escaped, true).await.unwrap();
        assert!(mem.get(line_break).await.unwrap().is_some());
        assert!(mem.get(literal).await.unwrap().is_some());

        // The plain row's text, copied back, deletes that row and no other.
        handle_clear_key(&mem, literal, true).await.unwrap();
        assert!(mem.get(literal).await.unwrap().is_none());
        assert!(mem.get(line_break).await.unwrap().is_some());
    }

    #[test]
    fn formatted_list_row_has_no_terminal_controls() {
        console::set_colors_enabled(false);
        assert_terminal_safe(&format_list_row(&hostile_entry()));
    }
}
