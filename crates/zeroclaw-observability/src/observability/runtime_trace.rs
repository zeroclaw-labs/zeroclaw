//! Compatibility shim for the doctor command's log-reading utilities.

use std::path::Path;

use zeroclaw_log::LogEvent;

pub use zeroclaw_log::{LogEvent as RuntimeTraceEvent, LogFilter, LogPage};

fn to_log_config(config: &zeroclaw_config::schema::ObservabilityConfig) -> zeroclaw_log::LogConfig {
    zeroclaw_log::LogConfig {
        log_persistence: config.log_persistence.as_wire().to_string(),
        log_persistence_path: config.log_persistence_path.clone(),
        log_persistence_max_entries: config.log_persistence_max_entries,
        log_persistence_max_bytes: config.log_persistence_max_bytes,
        log_persistence_rotate_daily: config.log_persistence_rotate_daily,
        log_persistence_retention_max_files: config.log_persistence_retention_max_files,
        log_persistence_retention_max_age_days: config.log_persistence_retention_max_age_days,
        log_persistence_max_entries_per_segment: config.log_persistence_max_entries_per_segment,
        log_tool_io: config.log_tool_io.as_wire().to_string(),
        log_tool_io_truncate_bytes: config.log_tool_io_truncate_bytes,
        log_tool_io_denylist: config.log_tool_io_denylist.clone(),
        log_llm_request_payload: config.log_llm_request_payload.as_wire().to_string(),
    }
}

/// Initialize log persistence from the observability config.
pub fn init_from_config(
    config: &zeroclaw_config::schema::ObservabilityConfig,
    workspace_dir: &Path,
) {
    zeroclaw_log::init_from_config(&to_log_config(config), workspace_dir);
    #[cfg(feature = "observability-otel")]
    super::otel_logs::configure(config);
    #[cfg(not(feature = "observability-otel"))]
    zeroclaw_log::clear_log_exporter();
}

/// Subscribe the existing rolling writer to this daemon generation. Capture
/// the installed sink's identity once. Mode and destination still require a
/// reload and may be ahead of the active writer in the published config.
pub fn bind_rolling_limit(live: zeroclaw_config::live::LiveConfigHandle) -> anyhow::Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use zeroclaw_config::schema::LogPersistence;
    let (data_dir, configured_path, active, limit) = {
        let config = live.read();
        if config.observability.log_persistence != LogPersistence::Rolling {
            return Ok(());
        }
        (
            config.data_dir.clone(),
            config.observability.log_persistence_path.clone(),
            resolve_trace_path(&config.observability, &config.data_dir),
            config.observability.log_persistence_max_entries,
        )
    };
    let applied = AtomicUsize::new(limit);
    zeroclaw_log::writer::bind_rolling_limit(&active, move || {
        // The writer must not wait for the config: a publisher can be queued
        // behind a caller that awaits a log flush. Until it can read the
        // config the cap is unknown, as it may just have been raised.
        let config = live.try_read()?;
        let obs = &config.observability;
        if obs.log_persistence == LogPersistence::Rolling
            && config.data_dir == data_dir
            && obs.log_persistence_path == configured_path
        {
            applied.store(obs.log_persistence_max_entries, Ordering::Relaxed);
        }
        // The published config can describe a log that only a reload opens.
        // Until then the open file keeps the last cap read for it.
        Some(applied.load(Ordering::Relaxed))
    })
}

/// Resolve the configured log path (used by the doctor command).
pub fn resolve_trace_path(
    config: &zeroclaw_config::schema::ObservabilityConfig,
    workspace_dir: &Path,
) -> std::path::PathBuf {
    let policy = zeroclaw_log::ResolvedPolicy::from_config(&to_log_config(config), workspace_dir);
    policy.path
}

/// Load a page of events. Replaces the old `load_events` shape with a
/// thin wrapper around the new paginated reader. The legacy
/// `event_filter` (single action match) and `contains` (substring) args
/// map straight onto the new [`LogFilter`] fields.
pub fn load_events(
    path: &Path,
    limit: usize,
    event_filter: Option<&str>,
    contains: Option<&str>,
) -> anyhow::Result<Vec<LogEvent>> {
    let filter = LogFilter {
        action: event_filter.map(str::to_string),
        q: contains.map(str::to_string),
        ..LogFilter::default()
    };
    let page = zeroclaw_log::load_page(path, &filter, limit)?;
    Ok(page.events)
}

/// Lookup a single event by id.
pub fn find_event_by_id(path: &Path, id: &str) -> anyhow::Result<Option<LogEvent>> {
    zeroclaw_log::find_event_by_id(path, id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use zeroclaw_config::{
        live::LiveConfig,
        schema::{Config, LogPersistence},
    };

    fn rolling_config(data_dir: &Path, limit: usize) -> Config {
        let mut config = Config {
            data_dir: data_dir.to_owned(),
            ..Default::default()
        };
        config.observability.log_persistence = LogPersistence::Rolling;
        config.observability.log_persistence_max_entries = limit;
        config
    }

    /// Records row `number` and returns the numbers the log then holds.
    fn append(number: usize) -> Vec<usize> {
        let mut event = LogEvent::new(
            zeroclaw_log::Severity::Info,
            "fixture",
            zeroclaw_log::EventCategory::Agent,
        );
        event.message = Some(number.to_string());
        zeroclaw_log::record_event(event);
        zeroclaw_log::flush_within(Duration::from_secs(10)).unwrap();
        std::fs::read_to_string(zeroclaw_log::active_log_path().unwrap())
            .unwrap()
            .lines()
            .map(|row| {
                let event: LogEvent = serde_json::from_str(row).unwrap();
                event.message.unwrap().parse().unwrap()
            })
            .collect()
    }

    /// A caller can wait for the writer while it holds a config read, with a
    /// publisher queued behind that read. The writer has to get past its rows
    /// without the config, or the three wait on each other. The cap may have
    /// been raised since the writer last read it, so those rows trim nothing.
    #[test]
    fn the_writer_does_not_wait_for_a_queued_publisher() {
        let _writer = zeroclaw_log::__private_test_writer_lock();
        let dir = tempfile::tempdir().unwrap();
        let config = rolling_config(dir.path(), 3);
        init_from_config(&config.observability, dir.path());
        let live = LiveConfig::new(config);
        bind_rolling_limit(live.handle()).unwrap();
        let publish = |limit| {
            let mut next = live.handle().snapshot();
            next.observability.log_persistence_max_entries = limit;
            live.publish(live.next_revision().unwrap(), next).unwrap();
        };
        publish(2);
        assert_eq!(append(1), [1]);
        assert_eq!(append(2), [1, 2]);
        publish(100);

        let handle = live.handle();
        std::thread::scope(|scope| {
            let read = handle.read();
            let (revision, unchanged) = (live.next_revision().unwrap(), (*read).clone());
            let publisher = live.clone();
            scope.spawn(move || publisher.publish(revision, unchanged).unwrap());
            let deadline = Instant::now() + Duration::from_secs(10);
            while handle.try_read().is_some() {
                assert!(Instant::now() < deadline, "no publisher queued");
                std::thread::yield_now();
            }
            assert_eq!(append(3), [1, 2, 3]);
            assert_eq!(append(4), [1, 2, 3, 4]);
            drop(read);
        });
        publish(1);
        assert_eq!(append(5), [5], "the next lookup that succeeds trims again");
    }

    #[test]
    fn existing_rolling_writer_follows_published_limit_only_for_its_own_file() {
        let _writer = zeroclaw_log::__private_test_writer_lock();
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config {
            data_dir: dir.path().to_owned(),
            ..Default::default()
        };
        config.observability.log_persistence_max_entries = 12;
        config.observability.log_persistence_path.clear();
        init_from_config(&config.observability, dir.path());
        let live = LiveConfig::new(config);
        bind_rolling_limit(live.handle()).unwrap();
        let path = zeroclaw_log::active_log_path().unwrap();
        let append = |number: usize| {
            let mut event = LogEvent::new(
                zeroclaw_log::Severity::Info,
                "fixture",
                zeroclaw_log::EventCategory::Agent,
            );
            event.message = Some(number.to_string());
            zeroclaw_log::record_event(event);
            zeroclaw_log::flush().unwrap();
            std::fs::read_to_string(&path).unwrap().lines().count()
        };
        let publish = |limit, target: &str| {
            let mut config = live.handle().snapshot();
            config.observability.log_persistence_max_entries = limit;
            config.observability.log_persistence_path = target.to_owned();
            live.publish(live.next_revision().unwrap(), config).unwrap();
        };
        for n in 1..=5 {
            assert_eq!(append(n), n);
        }
        publish(2, "");
        assert_eq!(append(6), 2);
        publish(15, "");
        assert_eq!(append(7), 3);
        publish(1, "other.jsonl");
        assert_eq!(append(8), 4);
        assert!(!dir.path().join("other.jsonl").exists());
        assert_eq!(zeroclaw_log::active_log_path().as_ref(), Some(&path));
        let mut other = live.handle().snapshot();
        other.observability.log_persistence_path.clear();
        other.data_dir = dir.path().join("other");
        live.publish(live.next_revision().unwrap(), other.clone())
            .unwrap();
        assert_eq!(append(9), 5);
        other.data_dir = dir.path().to_owned();
        other.observability.log_persistence = zeroclaw_config::schema::LogPersistence::Full;
        live.publish(live.next_revision().unwrap(), other.clone())
            .unwrap();
        assert_eq!(append(10), 6);
        other.observability.log_persistence = zeroclaw_config::schema::LogPersistence::Rolling;
        live.publish(live.next_revision().unwrap(), other).unwrap();
        publish(0, "");
        assert_eq!(append(11), 1);
        let mut disabled = live.handle().snapshot();
        disabled.observability.log_persistence = zeroclaw_config::schema::LogPersistence::None;
        init_from_config(&disabled.observability, dir.path());
        live.publish(live.next_revision().unwrap(), disabled)
            .unwrap();
        bind_rolling_limit(live.handle()).unwrap();
    }
}
