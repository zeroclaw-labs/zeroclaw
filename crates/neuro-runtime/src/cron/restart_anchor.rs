use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use neuro_config::schema::Config;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use super::schedule::next_run_for_schedule;
use super::store::update_job_next_run;
use super::Schedule;

static RECORDED_LIFECYCLE_PATHS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

fn recorded_lifecycle_paths() -> &'static Mutex<HashSet<PathBuf>> {
    RECORDED_LIFECYCLE_PATHS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Persistent daemon lifecycle state — single source of truth for restart anchoring.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DaemonLifecycleState {
    pub session_id: String,
    pub last_start_epoch: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_stop_epoch: Option<i64>,
}

pub fn lifecycle_state_path(config: &Config) -> PathBuf {
    config.data_dir.join("state").join("daemon-lifecycle.json")
}

pub fn read_lifecycle_state(config: &Config) -> Option<DaemonLifecycleState> {
    let path = lifecycle_state_path(config);
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn read_restart_anchor(config: &Config) -> Result<DateTime<Utc>> {
    let state = read_lifecycle_state(config).context(
        "no restart anchor recorded yet — start the Neuro daemon before scheduling after_restart jobs",
    )?;
    DateTime::from_timestamp(state.last_start_epoch, 0).with_context(|| {
        format!(
            "invalid last_start_epoch in lifecycle state: {}",
            state.last_start_epoch
        )
    })
}

/// Record a cold daemon start once per process. Returns `true` when a new anchor
/// was written (used to reschedule pending `after_restart` jobs).
pub fn record_daemon_start_once(config: &Config) -> Result<bool> {
    let path = lifecycle_state_path(config);
    {
        let mut recorded = recorded_lifecycle_paths()
            .lock()
            .expect("lifecycle path registry lock poisoned");
        if !recorded.insert(path.clone()) {
            return Ok(false);
        }
    }

    let now = Utc::now();
    let session_id = now.format("%Y%m%d-%H%M%S").to_string();
    let previous_stop = read_lifecycle_state(config).and_then(|state| state.last_stop_epoch);
    let state = DaemonLifecycleState {
        session_id,
        last_start_epoch: now.timestamp(),
        last_stop_epoch: previous_stop,
    };

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| {
            format!("Failed to create lifecycle state directory {}", parent.display())
        })?;
    }
    std::fs::write(&path, serde_json::to_string_pretty(&state)? + "\n")
        .with_context(|| format!("Failed to write {}", path.display()))?;

    Ok(true)
}

pub fn compute_next_run(
    config: &Config,
    schedule: &Schedule,
    from: DateTime<Utc>,
) -> Result<DateTime<Utc>> {
    match schedule {
        Schedule::AfterRestart { after_seconds } => {
            if *after_seconds == 0 {
                bail!("Invalid schedule: after_seconds must be > 0");
            }
            let anchor = read_restart_anchor(config)?;
            let delay = ChronoDuration::seconds(i64::try_from(*after_seconds).context(
                "Invalid schedule: after_seconds is too large for DateTime arithmetic",
            )?);
            anchor.checked_add_signed(delay).ok_or_else(|| {
                ::neuro_log::record!(
                    ERROR,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Fail)
                        .with_outcome(::neuro_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"after_seconds": *after_seconds})),
                    "cron schedule: after_restart overflowed DateTime arithmetic"
                );
                anyhow::Error::msg("after_restart overflowed DateTime arithmetic")
            })
        }
        other => next_run_for_schedule(other, from),
    }
}

pub fn reschedule_pending_after_restart_jobs(config: &Config) -> Result<usize> {
    let jobs = super::list_jobs(config)?;
    let now = Utc::now();
    let mut updated = 0usize;

    for job in jobs {
        if !job.enabled {
            continue;
        }
        let Schedule::AfterRestart { .. } = &job.schedule else {
            continue;
        };
        let next_run = compute_next_run(config, &job.schedule, now)?;
        update_job_next_run(config, &job.id, next_run)?;
        updated += 1;
    }

    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cron::Schedule;
    use tempfile::TempDir;

    fn test_config(tmp: &TempDir) -> Config {
        let config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        config
    }

    #[test]
    fn record_and_read_restart_anchor() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        assert!(record_daemon_start_once(&config).unwrap());
        assert!(!record_daemon_start_once(&config).unwrap());

        let anchor = read_restart_anchor(&config).unwrap();
        let state = read_lifecycle_state(&config).unwrap();
        assert_eq!(anchor.timestamp(), state.last_start_epoch);
    }

    #[test]
    fn compute_next_run_after_restart_offsets_from_anchor() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        record_daemon_start_once(&config).unwrap();
        let anchor = read_restart_anchor(&config).unwrap();
        let schedule = Schedule::AfterRestart {
            after_seconds: 3600,
        };
        let next = compute_next_run(&config, &schedule, Utc::now()).unwrap();
        assert_eq!(next, anchor + ChronoDuration::hours(1));
    }
}
