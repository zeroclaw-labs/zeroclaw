use crate::budget;
use crate::policy::PolicyEnforcer;
use crate::sqlite_permissions::{check_sqlite_storage, prepare_existing_sqlite_storage};
use anyhow::Result;
use chrono::{DateTime, Duration, Local, NaiveDate, Utc};
use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration as StdDuration, SystemTime};
use zeroclaw_config::schema::MemoryConfig;

const HYGIENE_INTERVAL_HOURS: i64 = 12;
const STATE_FILE: &str = "memory_hygiene_state.json";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct HygieneReport {
    archived_memory_files: u64,
    archived_session_files: u64,
    purged_memory_archives: u64,
    purged_session_archives: u64,
    pruned_conversation_rows: u64,
    pruned_daily_rows: u64,
    pruned_core_rows: u64,
}

impl HygieneReport {
    fn total_actions(&self) -> u64 {
        self.archived_memory_files
            + self.archived_session_files
            + self.purged_memory_archives
            + self.purged_session_archives
            + self.pruned_conversation_rows
            + self.pruned_daily_rows
            + self.pruned_core_rows
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct HygieneState {
    last_run_at: Option<String>,
    last_report: HygieneReport,
}

/// Run memory/session hygiene if the cadence window has elapsed.
/// This function is intentionally best-effort: callers should log and continue on failure.
pub fn run_if_due(config: &MemoryConfig, workspace_dir: &Path) -> Result<()> {
    if !config.hygiene_enabled {
        return Ok(());
    }

    if !should_run_now(workspace_dir)? {
        return Ok(());
    }

    let mut report = HygieneReport {
        archived_memory_files: archive_daily_memory_files(
            workspace_dir,
            config.archive_after_days,
        )?,
        archived_session_files: archive_session_files(workspace_dir, config.archive_after_days)?,
        purged_memory_archives: purge_memory_archives(workspace_dir, config.purge_after_days)?,
        purged_session_archives: purge_session_archives(workspace_dir, config.purge_after_days)?,
        ..Default::default()
    };
    // A previous store's brain.db can remain in the workspace after a backend switch.
    let kind = crate::backend_kind_from_dotted(&config.backend);
    if crate::memory_backend_profile(&kind).uses_sqlite_hygiene {
        // Use policy engine for per-category retention overrides.
        let enforcer = PolicyEnforcer::new(&config.policy);
        let conversation_retention = enforcer.retention_days_for_category(
            &crate::traits::MemoryCategory::Conversation,
            config.conversation_retention_days,
        );
        let daily_retention = enforcer.retention_days_for_category(
            &crate::traits::MemoryCategory::Daily,
            config.daily_retention_days,
        );
        let core_retention = enforcer.retention_days_for_category(
            &crate::traits::MemoryCategory::Core,
            config.core_retention_days,
        );

        report.pruned_conversation_rows =
            prune_category_rows(workspace_dir, conversation_retention, "conversation", false)?;
        report.pruned_daily_rows =
            prune_category_rows(workspace_dir, daily_retention, "daily", false)?;
        report.pruned_core_rows = prune_category_rows(workspace_dir, core_retention, "core", true)?;
        let budget_report = compact_budget_rows(workspace_dir, config)?;
        report.pruned_daily_rows += budget_report.daily_rows;
        report.pruned_core_rows += budget_report.core_rows;
    }

    // Retention cleanup is independent from new audit collection: disabling
    // audit stops new rows, but existing sensitive rows still honor retention.
    if let Err(e) = prune_audit_entries(workspace_dir, config.audit_retention_days) {
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
            "audit pruning skipped"
        );
    }

    write_state(workspace_dir, &report)?;

    if report.total_actions() > 0 {
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            &format!(
                "memory hygiene complete: archived_memory={} archived_sessions={} purged_memory={} purged_sessions={} pruned_conversation={} pruned_daily={} pruned_core={}",
                report.archived_memory_files,
                report.archived_session_files,
                report.purged_memory_archives,
                report.purged_session_archives,
                report.pruned_conversation_rows,
                report.pruned_daily_rows,
                report.pruned_core_rows,
            )
        );
    }

    Ok(())
}

fn should_run_now(workspace_dir: &Path) -> Result<bool> {
    let path = state_path(workspace_dir);
    if !path.exists() {
        return Ok(true);
    }

    let raw = fs::read_to_string(&path)?;
    let state: HygieneState = match serde_json::from_str(&raw) {
        Ok(s) => s,
        Err(_) => return Ok(true),
    };

    let Some(last_run_at) = state.last_run_at else {
        return Ok(true);
    };

    let last = match DateTime::parse_from_rfc3339(&last_run_at) {
        Ok(ts) => ts.with_timezone(&Utc),
        Err(_) => return Ok(true),
    };

    Ok(Utc::now().signed_duration_since(last) >= Duration::hours(HYGIENE_INTERVAL_HOURS))
}

fn write_state(workspace_dir: &Path, report: &HygieneReport) -> Result<()> {
    let path = state_path(workspace_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let state = HygieneState {
        last_run_at: Some(Utc::now().to_rfc3339()),
        last_report: report.clone(),
    };
    let json = serde_json::to_vec_pretty(&state)?;
    fs::write(path, json)?;
    Ok(())
}

fn state_path(workspace_dir: &Path) -> PathBuf {
    workspace_dir.join("state").join(STATE_FILE)
}

fn archive_daily_memory_files(workspace_dir: &Path, archive_after_days: u32) -> Result<u64> {
    if archive_after_days == 0 {
        return Ok(0);
    }

    let memory_dir = workspace_dir.join("memory");
    if !memory_dir.is_dir() {
        return Ok(0);
    }

    let archive_dir = memory_dir.join("archive");
    fs::create_dir_all(&archive_dir)?;

    let cutoff = Local::now().date_naive() - Duration::days(i64::from(archive_after_days));
    let mut moved = 0_u64;

    for entry in fs::read_dir(&memory_dir)? {
        let entry = entry?;
        let path = entry.path();

        if path.is_dir() {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }

        let Some(filename) = path.file_name().and_then(|f| f.to_str()) else {
            continue;
        };

        let Some(file_date) = memory_date_from_filename(filename) else {
            continue;
        };

        if file_date < cutoff {
            move_to_archive(&path, &archive_dir)?;
            moved += 1;
        }
    }

    Ok(moved)
}

fn archive_session_files(workspace_dir: &Path, archive_after_days: u32) -> Result<u64> {
    if archive_after_days == 0 {
        return Ok(0);
    }

    let sessions_dir = workspace_dir.join("sessions");
    if !sessions_dir.is_dir() {
        return Ok(0);
    }

    let archive_dir = sessions_dir.join("archive");
    fs::create_dir_all(&archive_dir)?;

    let cutoff_date = Local::now().date_naive() - Duration::days(i64::from(archive_after_days));
    let cutoff_time = SystemTime::now()
        .checked_sub(StdDuration::from_secs(
            u64::from(archive_after_days) * 24 * 60 * 60,
        ))
        .unwrap_or(SystemTime::UNIX_EPOCH);

    let mut moved = 0_u64;
    for entry in fs::read_dir(&sessions_dir)? {
        let entry = entry?;
        let path = entry.path();

        if path.is_dir() {
            continue;
        }

        let Some(filename) = path.file_name().and_then(|f| f.to_str()) else {
            continue;
        };

        // The JSONL session backend keeps live transcripts here and never reads
        // the archive.
        if filename.ends_with(".jsonl") || !is_legacy_session_artifact(filename) {
            continue;
        }

        let is_old = if let Some(date) = date_prefix(filename) {
            date < cutoff_date
        } else {
            is_older_than(&path, cutoff_time)
        };

        if is_old {
            move_to_archive(&path, &archive_dir)?;
            moved += 1;
        }
    }

    Ok(moved)
}

fn is_legacy_session_artifact(filename: &str) -> bool {
    date_prefix(filename).is_some()
        || filename.ends_with(".jsonl")
        || filename.ends_with(".jsonl.migrated")
}

fn is_legacy_migrated_archive_name(filename: &str) -> bool {
    let Some((_, suffix)) = filename
        .strip_suffix(".migrated")
        .and_then(|stem| stem.rsplit_once(".jsonl_"))
    else {
        return false;
    };
    // Older hygiene runs inserted a number from 1 through 9999 before `.migrated`.
    (1..=4).contains(&suffix.len())
        && !suffix.starts_with('0')
        && suffix.bytes().all(|byte| byte.is_ascii_digit())
}

fn purge_memory_archives(workspace_dir: &Path, purge_after_days: u32) -> Result<u64> {
    if purge_after_days == 0 {
        return Ok(0);
    }

    let archive_dir = workspace_dir.join("memory").join("archive");
    if !archive_dir.is_dir() {
        return Ok(0);
    }

    let cutoff = Local::now().date_naive() - Duration::days(i64::from(purge_after_days));
    let mut removed = 0_u64;

    for entry in fs::read_dir(&archive_dir)? {
        let entry = entry?;
        let path = entry.path();

        if path.is_dir() {
            continue;
        }

        let Some(filename) = path.file_name().and_then(|f| f.to_str()) else {
            continue;
        };

        let Some(file_date) = memory_date_from_filename(filename) else {
            continue;
        };

        if file_date < cutoff {
            fs::remove_file(&path)?;
            removed += 1;
        }
    }

    Ok(removed)
}

fn purge_session_archives(workspace_dir: &Path, purge_after_days: u32) -> Result<u64> {
    if purge_after_days == 0 {
        return Ok(0);
    }

    let archive_dir = workspace_dir.join("sessions").join("archive");
    if !archive_dir.is_dir() {
        return Ok(0);
    }

    let cutoff_date = Local::now().date_naive() - Duration::days(i64::from(purge_after_days));
    let cutoff_time = SystemTime::now()
        .checked_sub(StdDuration::from_secs(
            u64::from(purge_after_days) * 24 * 60 * 60,
        ))
        .unwrap_or(SystemTime::UNIX_EPOCH);

    let mut removed = 0_u64;
    for entry in fs::read_dir(&archive_dir)? {
        let entry = entry?;
        let path = entry.path();

        if path.is_dir() {
            continue;
        }

        let Some(filename) = path.file_name().and_then(|f| f.to_str()) else {
            continue;
        };

        if !is_legacy_session_artifact(filename) && !is_legacy_migrated_archive_name(filename) {
            continue;
        }

        let is_old = if let Some(date) = date_prefix(filename) {
            date < cutoff_date
        } else {
            is_older_than(&path, cutoff_time)
        };

        if is_old {
            fs::remove_file(&path)?;
            removed += 1;
        }
    }

    Ok(removed)
}

fn prune_category_rows(
    workspace_dir: &Path,
    retention_days: u32,
    category: &str,
    use_created_at: bool,
) -> Result<u64> {
    if retention_days == 0 {
        return Ok(0);
    }

    let db_path = workspace_dir.join("memory").join("brain.db");
    if !db_path.exists() {
        return Ok(0);
    }

    let conn = Connection::open(db_path)?;
    // Use WAL so hygiene pruning doesn't block agent reads
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
    let cutoff = (Local::now() - Duration::days(i64::from(retention_days))).to_rfc3339();

    let timestamp_col = if use_created_at {
        "created_at"
    } else {
        "updated_at"
    };
    let sql = format!(
        "DELETE FROM memories
         WHERE category = ?1 AND julianday({timestamp_col}) < julianday(?2) AND pinned = 0",
    );
    let affected = conn.execute(&sql, params![category, cutoff])?;

    Ok(u64::try_from(affected).unwrap_or(0))
}

#[derive(Debug, Clone, Copy, Default)]
struct BudgetRows {
    core_rows: u64,
    daily_rows: u64,
}

fn compact_budget_rows(workspace_dir: &Path, config: &MemoryConfig) -> Result<BudgetRows> {
    if config.core_max_rows == 0 && config.core_max_bytes == 0 && config.daily_max_rows == 0 {
        return Ok(BudgetRows::default());
    }

    let db_path = workspace_dir.join("memory").join("brain.db");
    if !db_path.exists() {
        return Ok(BudgetRows::default());
    }

    let conn = Connection::open(db_path)?;
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
    let core = budget::compact_category_to_budget(&conn, "core", config)?;
    let daily = budget::compact_category_to_budget(&conn, "daily", config)?;
    Ok(BudgetRows {
        core_rows: core.evicted_by_count + core.evicted_by_bytes,
        daily_rows: daily.evicted_by_count + daily.evicted_by_bytes,
    })
}

fn prune_audit_entries(workspace_dir: &Path, retention_days: u32) -> Result<()> {
    if retention_days == 0 {
        return Ok(());
    }

    let Some(db_path) = prepare_existing_sqlite_storage(workspace_dir, "audit.db")? else {
        return Ok(());
    };

    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE;
    #[cfg(unix)]
    let flags = flags | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let conn = Connection::open_with_flags(&db_path, flags)?;
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
    check_sqlite_storage(&db_path)?;
    let cutoff = (Local::now() - Duration::days(i64::from(retention_days))).to_rfc3339();

    // Timestamps carry the local offset at write time; compare instants,
    // not RFC 3339 text, so offset changes do not reorder rows.
    let affected = conn.execute(
        "DELETE FROM memory_audit WHERE julianday(timestamp) < julianday(?1)",
        params![cutoff],
    )?;

    if affected > 0 {
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(
                ::serde_json::json!({"affected": affected, "retention_days": retention_days})
            ),
            "pruned  audit entries older than  days"
        );
    }

    Ok(())
}

fn memory_date_from_filename(filename: &str) -> Option<NaiveDate> {
    let stem = filename.strip_suffix(".md")?;
    // Split on '_' first (handles YYYY-MM-DD_suffix.md).
    let date_part = stem.split('_').next().unwrap_or(stem);
    // If the date part has more than 10 chars (e.g. 2026-03-28-1442),
    // take only the YYYY-MM-DD prefix.
    let date_str = if date_part.len() > 10 {
        date_part.get(..10)?
    } else {
        date_part
    };
    NaiveDate::parse_from_str(date_str, "%Y-%m-%d").ok()
}

fn date_prefix(filename: &str) -> Option<NaiveDate> {
    if filename.len() < 10 {
        return None;
    }
    let boundary = {
        let mut i = 10.min(filename.len());
        while i > 0 && !filename.is_char_boundary(i) {
            i -= 1;
        }
        i
    };
    let (date, _) = filename.split_at_checked(boundary)?;
    NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()
}

fn is_older_than(path: &Path, cutoff: SystemTime) -> bool {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .map(|modified| modified < cutoff)
        .unwrap_or(false)
}

fn move_to_archive(src: &Path, archive_dir: &Path) -> Result<()> {
    let Some(filename) = src.file_name().and_then(|f| f.to_str()) else {
        return Ok(());
    };

    let target = unique_archive_target(archive_dir, filename);
    fs::rename(src, target)?;
    Ok(())
}

fn unique_archive_target(archive_dir: &Path, filename: &str) -> PathBuf {
    let direct = archive_dir.join(filename);
    if !direct.exists() {
        return direct;
    }

    let (stem, ext) = split_name(filename);
    for i in 1..10_000 {
        let candidate = if ext.is_empty() {
            archive_dir.join(format!("{stem}_{i}"))
        } else {
            archive_dir.join(format!("{stem}_{i}.{ext}"))
        };
        if !candidate.exists() {
            return candidate;
        }
    }

    direct
}

fn split_name(filename: &str) -> (&str, &str) {
    if let Some(stem) = filename.strip_suffix(".jsonl.migrated") {
        return (stem, "jsonl.migrated");
    }
    match filename.rsplit_once('.') {
        Some((stem, ext)) => (stem, ext),
        None => (filename, ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlite::SqliteMemory;
    use crate::traits::{Memory, MemoryCategory, StoreOptions};
    use tempfile::TempDir;

    fn default_cfg() -> MemoryConfig {
        MemoryConfig::default()
    }

    fn set_old_mtime(path: &Path, days_old: i64) {
        let old = (SystemTime::now() - StdDuration::from_secs(days_old as u64 * 24 * 60 * 60))
            .max(SystemTime::UNIX_EPOCH);
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(old))
            .unwrap();
    }

    #[test]
    fn archives_old_daily_memory_files() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();
        fs::create_dir_all(workspace.join("memory")).unwrap();

        let old = (Local::now().date_naive() - Duration::days(10))
            .format("%Y-%m-%d")
            .to_string();
        let today = Local::now().date_naive().format("%Y-%m-%d").to_string();

        let old_file = workspace.join("memory").join(format!("{old}.md"));
        let today_file = workspace.join("memory").join(format!("{today}.md"));
        fs::write(&old_file, "old note").unwrap();
        fs::write(&today_file, "fresh note").unwrap();

        run_if_due(&default_cfg(), workspace).unwrap();

        assert!(!old_file.exists(), "old daily file should be archived");
        assert!(
            workspace
                .join("memory")
                .join("archive")
                .join(format!("{old}.md"))
                .exists(),
            "old daily file should exist in memory/archive"
        );
        assert!(today_file.exists(), "today file should remain in place");
    }

    #[test]
    fn archives_old_session_files() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();
        fs::create_dir_all(workspace.join("sessions")).unwrap();

        let old = (Local::now().date_naive() - Duration::days(10))
            .format("%Y-%m-%d")
            .to_string();
        let old_name = format!("{old}-agent.log");
        let old_file = workspace.join("sessions").join(&old_name);
        fs::write(&old_file, "old session").unwrap();

        run_if_due(&default_cfg(), workspace).unwrap();

        assert!(!old_file.exists(), "old session file should be archived");
        assert!(
            workspace
                .join("sessions")
                .join("archive")
                .join(&old_name)
                .exists(),
            "archived session file should exist"
        );
    }

    #[test]
    fn keeps_sqlite_session_artifacts_out_of_archives() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();
        let sessions_dir = workspace.join("sessions");
        fs::create_dir_all(&sessions_dir).unwrap();

        let protected = ["sessions.db", "sessions.db-wal", "sessions.db-shm"];
        for filename in protected {
            let path = sessions_dir.join(filename);
            fs::write(&path, "sqlite artifact").unwrap();
            set_old_mtime(&path, 10);
        }

        run_if_due(&default_cfg(), workspace).unwrap();

        for filename in protected {
            assert!(
                sessions_dir.join(filename).exists(),
                "{filename} should remain in the hot sessions directory"
            );
            assert!(
                !sessions_dir.join("archive").join(filename).exists(),
                "{filename} must not be moved into the session archive"
            );
        }
    }

    #[test]
    fn keeps_idle_jsonl_sessions_loadable() {
        use zeroclaw_api::model_provider::ChatMessage;

        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();
        let sessions = zeroclaw_infra::make_session_backend(workspace, "jsonl").unwrap();
        // Past the archive window, and past the purge window as well.
        for (key, days_idle) in [("idle", 10), ("long_idle", 40)] {
            sessions.append(key, &ChatMessage::user("hello")).unwrap();
            let file = workspace.join("sessions").join(format!("{key}.jsonl"));
            set_old_mtime(&file, days_idle);
        }

        run_if_due(&default_cfg(), workspace).unwrap();

        for key in ["idle", "long_idle"] {
            assert_eq!(
                sessions.load(key).len(),
                1,
                "session {key} should keep its history"
            );
        }
    }

    #[test]
    fn archives_old_migrated_jsonl_session_files() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();
        let sessions_dir = workspace.join("sessions");
        fs::create_dir_all(&sessions_dir).unwrap();

        let migrated = sessions_dir.join("old_session.jsonl.migrated");
        fs::write(&migrated, "migrated session").unwrap();
        set_old_mtime(&migrated, 10);

        run_if_due(&default_cfg(), workspace).unwrap();

        assert!(!migrated.exists());
        assert!(
            sessions_dir
                .join("archive")
                .join("old_session.jsonl.migrated")
                .exists()
        );
    }

    #[test]
    fn purges_old_legacy_session_archives_but_keeps_sqlite_artifacts() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();
        let archive_dir = workspace.join("sessions").join("archive");
        fs::create_dir_all(&archive_dir).unwrap();

        let protected = ["sessions.db", "sessions.db-wal", "sessions.db-shm"];
        for filename in protected {
            let path = archive_dir.join(filename);
            fs::write(&path, "sqlite artifact").unwrap();
            set_old_mtime(&path, 40);
        }

        let legacy_file = archive_dir.join("legacy_session.jsonl");
        fs::write(&legacy_file, "legacy session").unwrap();
        set_old_mtime(&legacy_file, 40);

        run_if_due(&default_cfg(), workspace).unwrap();

        assert!(
            !legacy_file.exists(),
            "old archived legacy session file should be purged"
        );
        for filename in protected {
            assert!(
                archive_dir.join(filename).exists(),
                "{filename} should remain in the session archive"
            );
        }
    }

    #[test]
    fn skips_second_run_within_cadence_window() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();
        fs::create_dir_all(workspace.join("memory")).unwrap();

        let old_a = (Local::now().date_naive() - Duration::days(10))
            .format("%Y-%m-%d")
            .to_string();
        let file_a = workspace.join("memory").join(format!("{old_a}.md"));
        fs::write(&file_a, "first").unwrap();

        run_if_due(&default_cfg(), workspace).unwrap();
        assert!(!file_a.exists(), "first old file should be archived");

        let old_b = (Local::now().date_naive() - Duration::days(9))
            .format("%Y-%m-%d")
            .to_string();
        let file_b = workspace.join("memory").join(format!("{old_b}.md"));
        fs::write(&file_b, "second").unwrap();

        // Should skip because cadence gate prevents a second immediate run.
        run_if_due(&default_cfg(), workspace).unwrap();
        assert!(
            file_b.exists(),
            "second file should remain because run is throttled"
        );
    }

    #[test]
    fn purges_old_memory_archives() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();
        let archive_dir = workspace.join("memory").join("archive");
        fs::create_dir_all(&archive_dir).unwrap();

        let old = (Local::now().date_naive() - Duration::days(40))
            .format("%Y-%m-%d")
            .to_string();
        let keep = (Local::now().date_naive() - Duration::days(5))
            .format("%Y-%m-%d")
            .to_string();

        let old_file = archive_dir.join(format!("{old}.md"));
        let keep_file = archive_dir.join(format!("{keep}.md"));
        fs::write(&old_file, "expired").unwrap();
        fs::write(&keep_file, "recent").unwrap();

        run_if_due(&default_cfg(), workspace).unwrap();

        assert!(!old_file.exists(), "old archived file should be purged");
        assert!(keep_file.exists(), "recent archived file should remain");
    }

    #[tokio::test]
    async fn prunes_brain_db_only_for_backends_that_use_it() {
        for (backend, should_prune) in [
            ("sqlite", true),
            ("sqlite.local", true),
            // A raw post-load override is not a migrated SQLite selection.
            ("lucid", false),
            ("postgres.remote", false),
            ("markdown", false),
            ("turso", false),
            ("turso.local", false),
        ] {
            check_backend_retention(backend, should_prune).await;
        }
    }

    #[tokio::test]
    async fn migrated_lucid_config_prunes_sqlite_rows() {
        let config = zeroclaw_config::migration::migrate_to_current(
            "schema_version = 3\n[memory]\nbackend = \"lucid\"\n[tools]\noptional = [\"*\"]\n",
        )
        .unwrap();
        assert_eq!(config.memory.backend, "sqlite");
        check_backend_retention(&config.memory.backend, true).await;
    }

    async fn check_backend_retention(backend: &str, should_prune: bool) {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();

        let mem = SqliteMemory::new("sqlite", workspace).unwrap();
        mem.store("conv_old", "outdated", MemoryCategory::Conversation, None)
            .await
            .unwrap();
        mem.store("core_keep", "durable", MemoryCategory::Core, None)
            .await
            .unwrap();
        drop(mem);

        let db_path = workspace.join("memory").join("brain.db");
        let conn = Connection::open(&db_path).unwrap();
        let old_cutoff = (Local::now() - Duration::days(60)).to_rfc3339();
        conn.execute(
            "UPDATE memories SET created_at = ?1, updated_at = ?1 WHERE key = 'conv_old'",
            params![old_cutoff],
        )
        .unwrap();
        drop(conn);

        let audit_db = seed_audit_db(workspace);
        let mut cfg = default_cfg();
        cfg.backend = backend.into();
        cfg.archive_after_days = 0;
        cfg.purge_after_days = 0;
        cfg.conversation_retention_days = 30;

        run_if_due(&cfg, workspace).unwrap();

        let mem2 = SqliteMemory::new("sqlite", workspace).unwrap();
        assert_eq!(
            mem2.get("conv_old").await.unwrap().is_none(),
            should_prune,
            "unexpected brain.db retention for {backend}"
        );
        assert!(
            mem2.get("core_keep").await.unwrap().is_some(),
            "core memory should remain"
        );
        assert_eq!(
            audit_row_count(&audit_db),
            1,
            "audit retention for {backend}"
        );
    }

    #[tokio::test]
    async fn prunes_old_daily_rows_in_sqlite_backend() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();

        let mem = SqliteMemory::new("sqlite", workspace).unwrap();
        mem.store("daily_old", "stale", MemoryCategory::Daily, None)
            .await
            .unwrap();
        mem.store("daily_recent", "fresh", MemoryCategory::Daily, None)
            .await
            .unwrap();
        drop(mem);

        let db_path = workspace.join("memory").join("brain.db");
        let conn = Connection::open(&db_path).unwrap();
        let old_cutoff = (Local::now() - Duration::days(60)).to_rfc3339();
        conn.execute(
            "UPDATE memories SET created_at = ?1, updated_at = ?1 WHERE key = 'daily_old'",
            params![old_cutoff],
        )
        .unwrap();
        drop(conn);

        let mut cfg = default_cfg();
        cfg.archive_after_days = 0;
        cfg.purge_after_days = 0;
        cfg.daily_retention_days = 30;

        run_if_due(&cfg, workspace).unwrap();

        let mem2 = SqliteMemory::new("sqlite", workspace).unwrap();
        assert!(
            mem2.get("daily_old").await.unwrap().is_none(),
            "old daily rows should be pruned"
        );
        assert!(
            mem2.get("daily_recent").await.unwrap().is_some(),
            "recent daily rows should remain"
        );
    }

    #[tokio::test]
    async fn zero_retention_disables_daily_pruning() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();

        let mem = SqliteMemory::new("sqlite", workspace).unwrap();
        mem.store("daily_old", "stale", MemoryCategory::Daily, None)
            .await
            .unwrap();
        drop(mem);

        let db_path = workspace.join("memory").join("brain.db");
        let conn = Connection::open(&db_path).unwrap();
        let old_cutoff = (Local::now() - Duration::days(60)).to_rfc3339();
        conn.execute(
            "UPDATE memories SET created_at = ?1, updated_at = ?1 WHERE key = 'daily_old'",
            params![old_cutoff],
        )
        .unwrap();
        drop(conn);

        let mut cfg = default_cfg();
        cfg.daily_retention_days = 0; // default: keep forever

        run_if_due(&cfg, workspace).unwrap();

        let mem2 = SqliteMemory::new("sqlite", workspace).unwrap();
        assert!(
            mem2.get("daily_old").await.unwrap().is_some(),
            "daily rows should be kept when retention_days = 0"
        );
    }

    #[tokio::test]
    async fn prunes_old_core_rows_when_configured() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();

        let mem = SqliteMemory::new("sqlite", workspace).unwrap();
        mem.store("core_old", "obsolete", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store(
            "core_updated",
            "touched recently",
            MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();
        drop(mem);

        let db_path = workspace.join("memory").join("brain.db");
        let conn = Connection::open(&db_path).unwrap();
        let old_cutoff = (Local::now() - Duration::days(120)).to_rfc3339();
        let recent = (Local::now() - Duration::days(1)).to_rfc3339();
        // core_old: both timestamps are old → should be pruned
        conn.execute(
            "UPDATE memories SET created_at = ?1, updated_at = ?1 WHERE key = 'core_old'",
            params![old_cutoff],
        )
        .unwrap();
        // core_updated: created_at is old but updated_at is recent → still pruned
        // because core pruning keys on created_at, not updated_at
        conn.execute(
            "UPDATE memories SET created_at = ?1, updated_at = ?2 WHERE key = 'core_updated'",
            params![old_cutoff, recent],
        )
        .unwrap();
        drop(conn);

        let mut cfg = default_cfg();
        cfg.archive_after_days = 0;
        cfg.purge_after_days = 0;
        cfg.core_retention_days = 90;

        run_if_due(&cfg, workspace).unwrap();

        let mem2 = SqliteMemory::new("sqlite", workspace).unwrap();
        assert!(
            mem2.get("core_old").await.unwrap().is_none(),
            "old core rows should be pruned when retention is configured"
        );
        assert!(
            mem2.get("core_updated").await.unwrap().is_none(),
            "core rows with old created_at should be pruned even if updated_at is recent"
        );
    }

    #[tokio::test]
    async fn run_if_due_enforces_the_core_row_budget() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();

        let mem = SqliteMemory::new("sqlite", workspace).unwrap();
        mem.store_with_options(
            "core_low",
            "low value fact",
            MemoryCategory::Core,
            None,
            StoreOptions::default().with_importance(0.1),
        )
        .await
        .unwrap();
        mem.store_with_options(
            "core_high",
            "high value fact",
            MemoryCategory::Core,
            None,
            StoreOptions::default().with_importance(0.9),
        )
        .await
        .unwrap();
        mem.store_with_options(
            "core_pinned",
            "pinned but low value",
            MemoryCategory::Core,
            None,
            StoreOptions {
                importance: Some(0.05),
                pinned: true,
                ..StoreOptions::default()
            },
        )
        .await
        .unwrap();
        drop(mem);

        let mut cfg = default_cfg();
        cfg.archive_after_days = 0;
        cfg.purge_after_days = 0;
        cfg.core_max_rows = 2;

        run_if_due(&cfg, workspace).unwrap();

        let mem2 = SqliteMemory::new("sqlite", workspace).unwrap();
        assert!(
            mem2.get("core_low").await.unwrap().is_none(),
            "lowest-value non-pinned row is evicted to meet the budget"
        );
        assert!(
            mem2.get("core_high").await.unwrap().is_some(),
            "higher-value row survives compaction"
        );
        assert!(
            mem2.get("core_pinned").await.unwrap().is_some(),
            "pinned row survives despite the lowest importance"
        );
    }

    #[test]
    fn date_from_filename_handles_hyphen_suffix() {
        let d = memory_date_from_filename("2026-03-28-1442.md");
        assert!(d.is_some(), "YYYY-MM-DD-HHMM.md should be parsed");
        assert_eq!(d.unwrap(), NaiveDate::from_ymd_opt(2026, 3, 28).unwrap());
    }

    #[test]
    fn date_from_filename_handles_underscore_suffix() {
        let d = memory_date_from_filename("2026-03-28_session_notes.md");
        assert!(d.is_some(), "YYYY-MM-DD_suffix.md should be parsed");
        assert_eq!(d.unwrap(), NaiveDate::from_ymd_opt(2026, 3, 28).unwrap());
    }

    #[test]
    fn date_from_filename_plain_date() {
        let d = memory_date_from_filename("2026-03-28.md");
        assert!(d.is_some(), "YYYY-MM-DD.md should be parsed");
        assert_eq!(d.unwrap(), NaiveDate::from_ymd_opt(2026, 3, 28).unwrap());
    }

    fn seed_audit_db(workspace: &Path) -> PathBuf {
        let db_path =
            crate::sqlite_permissions::prepare_sqlite_storage(workspace, "audit.db").unwrap();
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE;
        #[cfg(unix)]
        let flags = flags | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let conn = Connection::open_with_flags(&db_path, flags).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS memory_audit (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 operation TEXT NOT NULL,
                 key TEXT,
                 namespace TEXT,
                 session_id TEXT,
                 timestamp TEXT NOT NULL,
                 metadata TEXT
             );",
        )
        .unwrap();
        let stale = (Local::now() - Duration::days(45)).to_rfc3339();
        let fresh = Local::now().to_rfc3339();
        conn.execute(
            "INSERT INTO memory_audit (operation, timestamp) VALUES ('store', ?1)",
            params![stale],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO memory_audit (operation, timestamp) VALUES ('store', ?1)",
            params![fresh],
        )
        .unwrap();
        db_path
    }

    fn audit_row_count(db_path: &Path) -> i64 {
        let conn = Connection::open(db_path).unwrap();
        conn.query_row("SELECT COUNT(*) FROM memory_audit", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn audit_pruning_compares_instants_across_utc_offsets() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();
        let db_path = seed_audit_db(workspace);
        let conn = Connection::open(&db_path).unwrap();
        conn.execute("DELETE FROM memory_audit", []).unwrap();
        let cutoff = chrono::Utc::now() - Duration::days(30);
        let minus_two = chrono::FixedOffset::west_opt(2 * 3600).unwrap();
        let plus_two = chrono::FixedOffset::east_opt(2 * 3600).unwrap();
        let recent = (cutoff + Duration::hours(1))
            .with_timezone(&minus_two)
            .to_rfc3339();
        let expired = (cutoff - Duration::hours(1))
            .with_timezone(&plus_two)
            .to_rfc3339();
        for (op, ts) in [("recent", &recent), ("expired", &expired)] {
            conn.execute(
                "INSERT INTO memory_audit (operation, timestamp) VALUES (?1, ?2)",
                params![op, ts],
            )
            .unwrap();
        }
        drop(conn);

        prune_audit_entries(workspace, 30).unwrap();

        let conn = Connection::open(&db_path).unwrap();
        let left: Vec<String> = conn
            .prepare("SELECT operation FROM memory_audit ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(left, vec!["recent".to_string()]);
    }

    #[test]
    fn prunes_stale_audit_rows_when_audit_enabled() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();
        let db_path = seed_audit_db(workspace);

        let mut cfg = default_cfg();
        cfg.audit_enabled = true;
        assert_eq!(cfg.audit_retention_days, 30);
        run_if_due(&cfg, workspace).unwrap();

        assert_eq!(
            audit_row_count(&db_path),
            1,
            "audit rows past audit_retention_days must be pruned"
        );
    }

    #[test]
    fn prunes_existing_audit_rows_when_audit_disabled() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();
        let db_path = seed_audit_db(workspace);

        let cfg = default_cfg();
        assert!(!cfg.audit_enabled);
        run_if_due(&cfg, workspace).unwrap();

        assert_eq!(
            audit_row_count(&db_path),
            1,
            "disabling collection must not disable retention for existing audit rows"
        );
    }

    #[test]
    fn disabled_audit_does_not_create_missing_audit_db_for_pruning() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();
        let audit_db = workspace.join("memory").join("audit.db");

        let cfg = default_cfg();
        assert!(!cfg.audit_enabled);
        run_if_due(&cfg, workspace).unwrap();

        assert!(
            !audit_db.exists(),
            "default-off audit must not create an audit db just to prune"
        );
        assert!(
            !workspace.join("memory").exists(),
            "audit pruning must not create the memory directory"
        );
    }

    #[cfg(unix)]
    #[test]
    fn audit_pruning_rejects_unsafe_sqlite_leaves_without_touching_outside_files() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        for suffix in ["", "-wal", "-shm"] {
            let root = TempDir::new().unwrap();
            let outside = TempDir::new().unwrap();
            let sentinel = outside.path().join("sentinel");
            fs::write(&sentinel, b"unchanged").unwrap();
            fs::set_permissions(&sentinel, fs::Permissions::from_mode(0o666)).unwrap();

            let db_path = seed_audit_db(root.path());
            let unsafe_path = crate::sqlite_permissions::sqlite_sidecar_path(&db_path, suffix);
            if suffix.is_empty() {
                fs::remove_file(&db_path).unwrap();
            }
            symlink(&sentinel, &unsafe_path).unwrap();

            assert!(prune_audit_entries(root.path(), 30).is_err(), "{suffix}");
            assert_eq!(fs::read(&sentinel).unwrap(), b"unchanged");
            assert_eq!(
                fs::metadata(&sentinel).unwrap().permissions().mode() & 0o777,
                0o666
            );
        }
    }
}
