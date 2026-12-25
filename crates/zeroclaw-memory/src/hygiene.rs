use crate::budget;
use crate::policy::PolicyEnforcer;
use crate::sqlite_permissions::{check_sqlite_storage, prepare_existing_sqlite_storage};
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Local, NaiveDate, Utc};
use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration as StdDuration, SystemTime};
use zeroclaw_api::session_keys::{
    JSONL_SESSION_FILE_SUFFIX, JSONL_SESSION_METADATA_FILE_SUFFIX,
    JSONL_SESSION_MIGRATED_FILE_SUFFIX, JSONL_SESSION_MIGRATED_METADATA_FILE_SUFFIX,
};
use zeroclaw_config::schema::MemoryConfig;
use zeroclaw_infra::session_store::with_session_directory_lock;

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

    let mut report = HygieneReport {
        archived_memory_files: archive_daily_memory_files(
            workspace_dir,
            config.archive_after_days,
        )?,
        archived_session_files: archive_session_files(workspace_dir, config.archive_after_days)?,
        purged_memory_archives: purge_memory_archives(workspace_dir, config.purge_after_days)?,
        purged_session_archives: purge_session_archives(workspace_dir, config.purge_after_days)?,
        pruned_conversation_rows: prune_category_rows(
            workspace_dir,
            conversation_retention,
            "conversation",
            false,
        )?,
        pruned_daily_rows: prune_category_rows(workspace_dir, daily_retention, "daily", false)?,
        pruned_core_rows: prune_category_rows(workspace_dir, core_retention, "core", true)?,
    };
    let budget_report = compact_budget_rows(workspace_dir, config)?;
    report.pruned_daily_rows += budget_report.daily_rows;
    report.pruned_core_rows += budget_report.core_rows;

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

        if path.is_dir() || !path.exists() {
            continue;
        }

        let Some(filename) = path.file_name().and_then(|f| f.to_str()) else {
            continue;
        };

        if let Some((stem, transcript_suffix, metadata_suffix)) = jsonl_transcript_parts(filename) {
            // Claims, appends and ownership writes hold the session store's
            // directory lock. Holding it from the retention check through both
            // renames means none of them sees the transcript without its
            // sidecar, which would read as an unattributed transcript that a
            // sole enabled agent may adopt.
            moved += with_session_directory_lock(&sessions_dir, || -> Result<u64> {
                // The listing is stale by now: check the pair again.
                if !path.exists() {
                    return Ok(0);
                }
                let metadata_path = sessions_dir.join(format!("{stem}{metadata_suffix}"));
                // An empty transcript paired with ownership metadata is a live
                // pre-message claim. Retain it until the first message arrives so
                // delayed sessions cannot lose attribution at the age boundary.
                if metadata_path.exists() && fs::metadata(&path)?.len() == 0 {
                    return Ok(0);
                }
                let is_old = if let Some(date) = date_prefix(filename) {
                    date < cutoff_date
                } else {
                    is_older_than(&path, cutoff_time)
                };
                if !is_old {
                    return Ok(0);
                }
                if metadata_path.exists() {
                    move_jsonl_pair_to_archive(
                        &path,
                        &metadata_path,
                        &archive_dir,
                        stem,
                        transcript_suffix,
                        metadata_suffix,
                    )?;
                    Ok(2)
                } else {
                    move_to_archive(&path, &archive_dir)?;
                    Ok(1)
                }
            })??;
            continue;
        }

        if let Some((stem, transcript_suffix)) = jsonl_metadata_parts(filename) {
            // A sidecar with a live transcript is handled as a pair when the
            // transcript reaches its retention boundary. A metadata-only file
            // can be a trusted ownership claim made before the first message;
            // retain it so a delayed append cannot lose attribution. Current
            // writers materialize an empty transcript with every claim, while
            // this compatibility path protects claims written by older builds.
            if sessions_dir
                .join(format!("{stem}{transcript_suffix}"))
                .exists()
            {
                continue;
            }
            continue;
        }

        if is_legacy_session_artifact(filename)
            && (date_prefix(filename).is_some_and(|date| date < cutoff_date)
                || (date_prefix(filename).is_none() && is_older_than(&path, cutoff_time)))
        {
            move_to_archive(&path, &archive_dir)?;
            moved += 1;
        }
    }

    Ok(moved)
}

fn is_legacy_session_artifact(filename: &str) -> bool {
    date_prefix(filename).is_some() || jsonl_transcript_parts(filename).is_some()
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

        if path.is_dir() || !path.exists() {
            continue;
        }

        let Some(filename) = path.file_name().and_then(|f| f.to_str()) else {
            continue;
        };

        if let Some((stem, _, metadata_suffix)) = jsonl_transcript_parts(filename) {
            let is_old = if let Some(date) = date_prefix(filename) {
                date < cutoff_date
            } else {
                is_older_than(&path, cutoff_time)
            };
            if is_old {
                let metadata_path = archive_dir.join(format!("{stem}{metadata_suffix}"));
                if metadata_path.exists() {
                    fs::remove_file(metadata_path)?;
                    removed += 1;
                }
                fs::remove_file(&path)?;
                removed += 1;
            }
            continue;
        }

        if let Some((stem, transcript_suffix)) = jsonl_metadata_parts(filename) {
            if archive_dir
                .join(format!("{stem}{transcript_suffix}"))
                .exists()
            {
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
            continue;
        }

        if (is_legacy_session_artifact(filename) || is_legacy_migrated_archive_name(filename))
            && (date_prefix(filename).is_some_and(|date| date < cutoff_date)
                || (date_prefix(filename).is_none() && is_older_than(&path, cutoff_time)))
        {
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

fn jsonl_transcript_parts(filename: &str) -> Option<(&str, &'static str, &'static str)> {
    filename
        .strip_suffix(JSONL_SESSION_MIGRATED_FILE_SUFFIX)
        .map(|stem| {
            (
                stem,
                JSONL_SESSION_MIGRATED_FILE_SUFFIX,
                JSONL_SESSION_MIGRATED_METADATA_FILE_SUFFIX,
            )
        })
        .or_else(|| {
            filename
                .strip_suffix(JSONL_SESSION_FILE_SUFFIX)
                .map(|stem| {
                    (
                        stem,
                        JSONL_SESSION_FILE_SUFFIX,
                        JSONL_SESSION_METADATA_FILE_SUFFIX,
                    )
                })
        })
}

fn jsonl_metadata_parts(filename: &str) -> Option<(&str, &'static str)> {
    filename
        .strip_suffix(JSONL_SESSION_MIGRATED_METADATA_FILE_SUFFIX)
        .map(|stem| (stem, JSONL_SESSION_MIGRATED_FILE_SUFFIX))
        .or_else(|| {
            filename
                .strip_suffix(JSONL_SESSION_METADATA_FILE_SUFFIX)
                .map(|stem| (stem, JSONL_SESSION_FILE_SUFFIX))
        })
}

#[cfg(test)]
thread_local! {
    /// Runs on this thread between the sidecar and transcript renames.
    static BETWEEN_PAIR_RENAMES: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

fn move_jsonl_pair_to_archive(
    transcript: &Path,
    metadata: &Path,
    archive_dir: &Path,
    stem: &str,
    transcript_suffix: &str,
    metadata_suffix: &str,
) -> Result<()> {
    let (transcript_target, metadata_target) =
        unique_jsonl_archive_targets(archive_dir, stem, transcript_suffix, metadata_suffix)?;

    // Move the transcript first. Until the sidecar follows, the key reads as
    // its owner's claim on a session with no messages, so another agent's
    // claim is refused even from a path that doesn't hold the store's lock.
    // If the sidecar rename fails and so does the rollback, that
    // metadata-only claim stays live, and hygiene retains it as a
    // pre-message claim.
    fs::rename(transcript, &transcript_target).with_context(|| {
        format!(
            "failed to archive JSONL transcript {}",
            transcript.display()
        )
    })?;
    #[cfg(test)]
    BETWEEN_PAIR_RENAMES.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook();
        }
    });
    if let Err(error) = fs::rename(metadata, &metadata_target) {
        let rollback = fs::rename(&transcript_target, transcript);
        let rollback_note = rollback
            .err()
            .map(|rollback_error| format!("; transcript rollback also failed: {rollback_error}"))
            .unwrap_or_default();
        return Err(error).with_context(|| {
            format!(
                "failed to archive JSONL ownership sidecar {}{rollback_note}",
                metadata.display()
            )
        });
    }
    Ok(())
}

fn unique_jsonl_archive_targets(
    archive_dir: &Path,
    stem: &str,
    transcript_suffix: &str,
    metadata_suffix: &str,
) -> Result<(PathBuf, PathBuf)> {
    for index in 0..10_000 {
        let candidate_stem = if index == 0 {
            stem.to_string()
        } else {
            format!("{stem}_{index}")
        };
        let transcript = archive_dir.join(format!("{candidate_stem}{transcript_suffix}"));
        let metadata = archive_dir.join(format!("{candidate_stem}{metadata_suffix}"));
        if !transcript.exists() && !metadata.exists() {
            return Ok((transcript, metadata));
        }
    }
    anyhow::bail!("could not allocate a unique JSONL session archive name for {stem}")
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
    fn archives_jsonl_ownership_sidecar_with_transcript() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();
        let sessions_dir = workspace.join("sessions");
        fs::create_dir_all(&sessions_dir).unwrap();

        let legacy_file = sessions_dir.join("legacy_session.jsonl");
        let metadata_file = sessions_dir.join("legacy_session.metadata.json");
        fs::write(&legacy_file, "legacy session").unwrap();
        fs::write(&metadata_file, r#"{"agent_alias":"agent_a"}"#).unwrap();
        set_old_mtime(&legacy_file, 10);
        // Fresh metadata must still follow an old transcript through hygiene.
        set_old_mtime(&metadata_file, 1);

        run_if_due(&default_cfg(), workspace).unwrap();

        assert!(
            !legacy_file.exists(),
            "old legacy JSONL session file should be archived"
        );
        assert!(
            !metadata_file.exists(),
            "ownership sidecar must leave the active session directory"
        );
        assert!(
            sessions_dir
                .join("archive")
                .join("legacy_session.jsonl")
                .exists(),
            "archived legacy JSONL session file should exist"
        );
        assert!(
            sessions_dir
                .join("archive")
                .join("legacy_session.metadata.json")
                .exists(),
            "ownership sidecar must be archived with its transcript"
        );
    }

    mod pair_move_races {
        //! Archive cleanup can run while the same process handles an inbound
        //! turn. Each test pauses a pair move between its two renames and
        //! runs a claim in that gap.

        use super::*;
        use std::collections::BTreeSet;
        use std::sync::{Arc, mpsc};
        use std::thread::JoinHandle;
        use zeroclaw_api::model_provider::ChatMessage;
        use zeroclaw_infra::session_backend::{
            SessionBackend, SessionClaimGrant, SessionOwnerClaim, SessionOwnershipDenial,
        };
        use zeroclaw_infra::session_store::SessionStore;

        const KEY: &str = "webhook_alice";

        type Turn = (
            std::io::Result<SessionOwnerClaim>,
            std::io::Result<Vec<ChatMessage>>,
        );

        fn grant(
            adopt_unattributed: bool,
        ) -> impl Fn(&mut dyn FnMut(&SessionClaimGrant)) + Send + Sync {
            move |effect: &mut dyn FnMut(&SessionClaimGrant)| {
                effect(&SessionClaimGrant {
                    channels: BTreeSet::new(),
                    adopt_unattributed,
                });
            }
        }

        /// A store holding agent A's explicitly owned transcript, past retention.
        fn old_pair_owned_by_a() -> (TempDir, Arc<SessionStore>) {
            let tmp = TempDir::new().unwrap();
            let store = Arc::new(SessionStore::new(tmp.path()).unwrap());
            store
                .append(KEY, &ChatMessage::user("agent A's private history"))
                .unwrap();
            store.set_session_agent_alias(KEY, "agent-a").unwrap();
            set_old_mtime(&transcript(tmp.path()), 10);
            (tmp, store)
        }

        fn transcript(workspace: &Path) -> PathBuf {
            workspace
                .join("sessions")
                .join(format!("{KEY}{JSONL_SESSION_FILE_SUFFIX}"))
        }

        fn sidecar(workspace: &Path) -> PathBuf {
            workspace
                .join("sessions")
                .join(format!("{KEY}{JSONL_SESSION_METADATA_FILE_SUFFIX}"))
        }

        /// Runs `mover` on its own thread and returns once it is paused
        /// between its two renames. Sending on the returned channel resumes it.
        fn pause_between_renames<T: Send + 'static>(
            mover: impl FnOnce() -> T + Send + 'static,
        ) -> (JoinHandle<T>, mpsc::Sender<()>) {
            let (paused_tx, paused_rx) = mpsc::channel();
            let (resume_tx, resume_rx) = mpsc::channel::<()>();
            let handle = std::thread::spawn(move || {
                BETWEEN_PAIR_RENAMES.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(move || {
                        paused_tx.send(()).unwrap();
                        resume_rx.recv().unwrap();
                    }));
                });
                mover()
            });
            paused_rx
                .recv_timeout(StdDuration::from_secs(10))
                .expect("the pair move should pause between its two renames");
            (handle, resume_tx)
        }

        /// An inbound turn: claim the key, then hydrate it, as the channel
        /// orchestrator does. It reports when it is done, so a caller can tell
        /// whether it ran inside the gap or waited for the move to finish.
        fn spawn_turn(
            store: &Arc<SessionStore>,
            agent: &'static str,
            adopt_unattributed: bool,
            message: Option<&'static str>,
        ) -> (JoinHandle<Turn>, mpsc::Receiver<()>) {
            let (done_tx, done_rx) = mpsc::channel();
            let store = Arc::clone(store);
            let handle = std::thread::spawn(move || {
                let claim =
                    store.claim_session_with_authority(KEY, agent, &grant(adopt_unattributed));
                let history = store.try_load(KEY);
                if let (Ok(SessionOwnerClaim::Claimed), Some(message)) = (&claim, message) {
                    store.append(KEY, &ChatMessage::user(message)).unwrap();
                }
                done_tx.send(()).unwrap();
                (claim, history)
            });
            (handle, done_rx)
        }

        fn archived_owner(workspace: &Path) -> serde_json::Value {
            let archive = workspace.join("sessions").join("archive");
            let sidecar = archive.join(format!("{KEY}{JSONL_SESSION_METADATA_FILE_SUFFIX}"));
            let owner: serde_json::Value =
                serde_json::from_slice(&fs::read(sidecar).unwrap()).unwrap();
            owner["agent_alias"].clone()
        }

        fn archived_history(workspace: &Path) -> String {
            let archive = workspace.join("sessions").join("archive");
            fs::read_to_string(archive.join(format!("{KEY}{JSONL_SESSION_FILE_SUFFIX}"))).unwrap()
        }

        /// The regression for the reported race: a sole enabled agent's turn
        /// overlapping cleanup of a transcript another agent owns explicitly.
        #[test]
        fn archive_cleanup_never_lets_a_sole_agent_adopt_a_foreign_transcript_mid_move() {
            let (tmp, store) = old_pair_owned_by_a();
            let workspace = tmp.path().to_path_buf();
            // B is the sole enabled agent, so it may adopt unattributed
            // transcripts. A's ownership is explicit, so B is refused.
            assert_eq!(
                store
                    .claim_session_with_authority(KEY, "agent-b", &grant(true))
                    .unwrap(),
                SessionOwnerClaim::Foreign(SessionOwnershipDenial::ForeignAgent("agent-a".into()))
            );

            let (cleanup, resume) = pause_between_renames({
                let workspace = workspace.clone();
                move || archive_session_files(&workspace, 7)
            });
            let (turn, turn_done) = spawn_turn(&store, "agent-b", true, None);
            // Give the turn time to land inside the gap if nothing holds it.
            let ran_in_gap = turn_done.recv_timeout(StdDuration::from_secs(1)).is_ok();
            resume.send(()).unwrap();
            assert_eq!(cleanup.join().unwrap().unwrap(), 2);
            let (claim, history) = turn.join().unwrap();

            // Transcript-first ordering alone would refuse a claim in the gap,
            // so this is what pins the lock: B's turn waits out the move.
            assert!(!ran_in_gap, "agent B's turn ran inside the pair move");
            let history = history.unwrap();
            assert!(
                history
                    .iter()
                    .all(|message| !message.content.contains("agent A")),
                "agent B hydrated agent A's history: {history:?}"
            );
            // Having waited, B starts a new conversation on the freed key.
            assert_eq!(claim.unwrap(), SessionOwnerClaim::Claimed);
            assert_eq!(archived_owner(&workspace), "agent-a");
            assert!(archived_history(&workspace).contains("agent A's private history"));
        }

        /// The owner's own turn during cleanup. If it ran in the gap, the
        /// second rename would carry its sidecar into the archive and leave
        /// its live conversation with no owner. The store's lock keeps it out
        /// of the gap.
        #[test]
        fn archive_cleanup_never_strips_the_owner_from_a_turn_that_overlaps_it() {
            let (tmp, store) = old_pair_owned_by_a();
            let workspace = tmp.path().to_path_buf();

            let (cleanup, resume) = pause_between_renames({
                let workspace = workspace.clone();
                move || archive_session_files(&workspace, 7)
            });
            let (turn, turn_done) = spawn_turn(&store, "agent-a", false, Some("agent A, later"));
            let _ = turn_done.recv_timeout(StdDuration::from_secs(1));
            resume.send(()).unwrap();
            assert_eq!(cleanup.join().unwrap().unwrap(), 2);
            let (claim, _history) = turn.join().unwrap();

            assert_eq!(claim.unwrap(), SessionOwnerClaim::Claimed);
            let live: Vec<String> = store
                .try_load(KEY)
                .unwrap()
                .into_iter()
                .map(|message| message.content)
                .collect();
            assert_eq!(live, ["agent A, later"]);
            assert_eq!(
                store.get_session_agent_alias(KEY).unwrap().as_deref(),
                Some("agent-a"),
                "the live conversation lost its owner"
            );
            assert_eq!(archived_owner(&workspace), "agent-a");
            assert!(archived_history(&workspace).contains("agent A's private history"));
        }

        /// A pair move that doesn't hold this process's lock, such as one
        /// made by another process. Moving the transcript first leaves the
        /// sidecar as the owner's claim during the gap, so the claim fails
        /// closed even then.
        #[test]
        fn an_unlocked_pair_move_still_refuses_a_sole_agent_claim_in_its_gap() {
            let (tmp, store) = old_pair_owned_by_a();
            let workspace = tmp.path().to_path_buf();
            let archive_dir = workspace.join("sessions").join("archive");
            fs::create_dir_all(&archive_dir).unwrap();

            let (mover, resume) = pause_between_renames({
                let workspace = workspace.clone();
                move || {
                    move_jsonl_pair_to_archive(
                        &transcript(&workspace),
                        &sidecar(&workspace),
                        &workspace.join("sessions").join("archive"),
                        KEY,
                        JSONL_SESSION_FILE_SUFFIX,
                        JSONL_SESSION_METADATA_FILE_SUFFIX,
                    )
                }
            });
            let claim = store.claim_session_with_authority(KEY, "agent-b", &grant(true));
            let history = store.try_load(KEY).unwrap();
            resume.send(()).unwrap();
            mover.join().unwrap().unwrap();

            assert_eq!(
                claim.unwrap(),
                SessionOwnerClaim::Foreign(SessionOwnershipDenial::ForeignAgent("agent-a".into()))
            );
            assert!(
                history.is_empty(),
                "agent B could read the transcript in the gap: {history:?}"
            );
            assert_eq!(archived_owner(&workspace), "agent-a");
            assert!(archived_history(&workspace).contains("agent A's private history"));
        }
    }

    #[test]
    fn keeps_a_recent_jsonl_pair_in_place() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();
        let sessions_dir = workspace.join("sessions");
        fs::create_dir_all(&sessions_dir).unwrap();

        let transcript_file = sessions_dir.join("recent.jsonl");
        let metadata_file = sessions_dir.join("recent.metadata.json");
        fs::write(
            &transcript_file,
            serde_json::to_string(&zeroclaw_api::model_provider::ChatMessage::user("hi")).unwrap(),
        )
        .unwrap();
        fs::write(&metadata_file, r#"{"agent_alias":"agent_a"}"#).unwrap();
        set_old_mtime(&transcript_file, 1);

        assert_eq!(archive_session_files(workspace, 7).unwrap(), 0);
        assert!(transcript_file.exists() && metadata_file.exists());
        assert!(!sessions_dir.join("archive").join("recent.jsonl").exists());
    }

    #[test]
    fn retains_legacy_metadata_only_claim_until_first_message() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();
        let sessions_dir = workspace.join("sessions");
        fs::create_dir_all(&sessions_dir).unwrap();

        let metadata_file = sessions_dir.join("delayed.metadata.json");
        fs::write(&metadata_file, r#"{"agent_alias":"agent_a"}"#).unwrap();
        set_old_mtime(&metadata_file, 10);

        run_if_due(&default_cfg(), workspace).unwrap();

        assert!(
            metadata_file.exists(),
            "a pre-message ownership claim must remain active"
        );
        assert!(
            !sessions_dir
                .join("archive")
                .join("delayed.metadata.json")
                .exists()
        );

        fs::write(
            sessions_dir.join("delayed.jsonl"),
            serde_json::to_string(&zeroclaw_api::model_provider::ChatMessage::user("first"))
                .unwrap(),
        )
        .unwrap();
        let metadata: serde_json::Value =
            serde_json::from_slice(&fs::read(metadata_file).unwrap()).unwrap();
        assert_eq!(metadata["agent_alias"], "agent_a");
    }

    #[test]
    fn retains_materialized_empty_claim_until_first_message() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();
        let sessions_dir = workspace.join("sessions");
        fs::create_dir_all(&sessions_dir).unwrap();

        let transcript_file = sessions_dir.join("delayed.jsonl");
        let metadata_file = sessions_dir.join("delayed.metadata.json");
        fs::write(&transcript_file, "").unwrap();
        fs::write(&metadata_file, r#"{"agent_alias":"agent_a"}"#).unwrap();
        set_old_mtime(&transcript_file, 10);
        set_old_mtime(&metadata_file, 10);

        run_if_due(&default_cfg(), workspace).unwrap();

        assert!(
            transcript_file.exists(),
            "an empty claimed transcript must remain active"
        );
        assert!(
            metadata_file.exists(),
            "ownership metadata must remain until the first message"
        );
        assert!(!sessions_dir.join("archive").join("delayed.jsonl").exists());
        assert!(
            !sessions_dir
                .join("archive")
                .join("delayed.metadata.json")
                .exists()
        );

        fs::write(
            transcript_file,
            serde_json::to_string(&zeroclaw_api::model_provider::ChatMessage::user("first"))
                .unwrap(),
        )
        .unwrap();
        let metadata: serde_json::Value =
            serde_json::from_slice(&fs::read(metadata_file).unwrap()).unwrap();
        assert_eq!(metadata["agent_alias"], "agent_a");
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
        let metadata_file = archive_dir.join("legacy_session.metadata.json");
        fs::write(&legacy_file, "legacy session").unwrap();
        fs::write(&metadata_file, r#"{"agent_alias":"agent_a"}"#).unwrap();
        set_old_mtime(&legacy_file, 40);
        // Retention follows the transcript even if ownership changed later.
        set_old_mtime(&metadata_file, 1);

        run_if_due(&default_cfg(), workspace).unwrap();

        assert!(
            !legacy_file.exists(),
            "old archived legacy session file should be purged"
        );
        assert!(
            !metadata_file.exists(),
            "archived ownership sidecar should be purged with its transcript"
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
    async fn prunes_old_conversation_rows_in_sqlite_backend() {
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

        let mut cfg = default_cfg();
        cfg.archive_after_days = 0;
        cfg.purge_after_days = 0;
        cfg.conversation_retention_days = 30;

        run_if_due(&cfg, workspace).unwrap();

        let mem2 = SqliteMemory::new("sqlite", workspace).unwrap();
        assert!(
            mem2.get("conv_old").await.unwrap().is_none(),
            "old conversation rows should be pruned"
        );
        assert!(
            mem2.get("core_keep").await.unwrap().is_some(),
            "core memory should remain"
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
