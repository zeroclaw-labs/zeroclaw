//! Observe bounded scalar edits in a supervised installation. The authority
//! owns the only runtime configuration. File identity, the values loaded at
//! startup and those now in force, the last eligible inputs and a digest of
//! other settings distinguish new edits from drift.

use crate::LiveConfigAuthority;
use crate::live_config_authority::remedy_command;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use zeroclaw_config::live::ConfigRevision;
use zeroclaw_config::schema::Config;

const MAX_BYTES: u64 = 1024 * 1024;
// Only settings with readers of the published config. Never run an external
// resolver or substitute publication alone for a required writer side effect
// (for example, a budget edit must also update the running cost tracker).
const SECTIONS: &[(&str, &[&str])] = &[
    ("pacing", &["step_timeout_secs"]),
    (
        "scheduler",
        &["max_tasks", "max_concurrent", "max_run_history"],
    ),
    ("reliability", &["scheduler_poll_secs", "scheduler_retries"]),
    (
        "heartbeat",
        &[
            "interval_minutes",
            "min_interval_minutes",
            "max_interval_minutes",
            "task_timeout_secs",
            "max_run_history",
            "adaptive",
        ],
    ),
    ("knowledge", &["max_nodes"]),
    ("observability", &["log_persistence_max_entries"]),
];
const PROFILE_FIELDS: &[&str] = &[
    "max_history_messages",
    "max_system_prompt_chars",
    "max_tool_result_chars",
    "keep_tool_context_turns",
    "memory_recall_limit",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    file: (u64, u64),
    modified: (i64, i64),
    changed: (i64, i64),
    size: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Directory(u64, u64, u32);

type Check<T> = Result<T, &'static str>;

/// A failure to open or read the file. Its stamp stays the same when the cause
/// clears, so unlike a refused edit it is worth another try.
const UNREADABLE: &str = "config could not be read";
const WRITABLE_DIR: &str = "config directory is writable by its group or other users";
const WRITABLE_FILE: &str = "config file is writable by its group or other users";

fn directory(path: &Path) -> Check<Directory> {
    let meta = std::fs::symlink_metadata(path.parent().ok_or("missing config directory")?)
        .map_err(|_| "unreadable config directory")?;
    if !meta.is_dir() {
        return Err("config directory path is a symlink or not a directory");
    }
    // SAFETY: geteuid takes no arguments and has no preconditions.
    if meta.uid() != unsafe { libc::geteuid() } {
        return Err("config directory is not owned by the daemon user");
    }
    if meta.mode() & 0o022 != 0 {
        return Err(WRITABLE_DIR);
    }
    Ok(Directory(meta.dev(), meta.ino(), meta.uid()))
}

fn stamp(meta: &std::fs::Metadata, root: Directory) -> Check<Stamp> {
    if !meta.is_file() || meta.nlink() != 1 {
        return Err("config file must be a regular file with a single link");
    }
    if meta.uid() != root.2 {
        return Err("config file is not owned by the daemon user");
    }
    if meta.mode() & 0o022 != 0 {
        return Err(WRITABLE_FILE);
    }
    if meta.len() > MAX_BYTES {
        return Err("oversized config file");
    }
    Ok(Stamp {
        file: (meta.dev(), meta.ino()),
        modified: (meta.mtime(), meta.mtime_nsec()),
        changed: (meta.ctime(), meta.ctime_nsec()),
        size: meta.len(),
    })
}

fn identity(path: &Path, root: Directory) -> Check<Stamp> {
    if directory(path)? != root {
        return Err("config directory replaced");
    }
    stamp(
        &std::fs::symlink_metadata(path).map_err(|_| "missing config file")?,
        root,
    )
}

fn plain_alias(alias: &str) -> bool {
    !alias.is_empty()
        && alias
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

/// What the daemon runs for every watched setting, whether or not the file
/// names it.
fn running(config: &Config) -> BTreeMap<String, String> {
    let profiles = config
        .runtime_profiles
        .keys()
        .filter(|alias| plain_alias(alias))
        .map(|alias| (format!("runtime_profiles.{alias}"), PROFILE_FIELDS));
    SECTIONS
        .iter()
        .map(|&(section, fields)| (section.to_owned(), fields))
        .chain(profiles)
        .flat_map(|(prefix, fields)| fields.iter().map(move |field| format!("{prefix}.{field}")))
        .filter_map(|key| config.get_prop(&key).ok().map(|value| (key, value)))
        .collect()
}

// Remove only the leaves below before fingerprinting the remaining TOML.
// Keep the profile tables themselves so a new alias cannot be materialized.
struct Sample {
    remainder: [u8; 32],
    values: BTreeMap<String, String>,
}

impl Sample {
    fn extract(
        values: &mut BTreeMap<String, String>,
        section: &mut toml::Table,
        prefix: &str,
        fields: &[&str],
    ) -> Check<()> {
        for &field in fields {
            // The loader cannot read a file that has both spellings, so leave
            // the setting to a reload while the file uses the older one.
            if field == "log_persistence_max_entries"
                && section.contains_key("runtime_trace_max_entries")
            {
                continue;
            }
            let Some(value) = section.remove(field) else {
                continue;
            };
            let scalar = match (field, value) {
                ("adaptive", toml::Value::Boolean(enabled)) => enabled.to_string(),
                ("adaptive", _) => return Err("invalid boolean setting"),
                ("scheduler_retries" | "keep_tool_context_turns", toml::Value::Integer(0)) => {
                    "0".to_owned()
                }
                // Zero can mean unlimited or disabled. Keep such values in
                // the fingerprint so their presence does not block startup,
                // but crossing the sentinel still needs the explicit writer.
                (_, zero @ toml::Value::Integer(0)) => {
                    section.insert(field.to_owned(), zero);
                    continue;
                }
                (_, toml::Value::Integer(n)) if n > 0 && n <= i64::from(u32::MAX) => n.to_string(),
                _ => return Err("invalid numeric setting"),
            };
            values.insert(format!("{prefix}.{field}"), scalar);
        }
        Ok(())
    }

    fn load(path: &Path, root: Directory, expected: Stamp) -> Check<Self> {
        use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt as _};
        use cap_std::fs::OpenOptionsExt as _;
        use std::io::Read;
        let parent = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path.parent().ok_or("missing config directory")?)
            .map_err(|_| UNREADABLE)?;
        let meta = parent.metadata().map_err(|_| UNREADABLE)?;
        if Directory(meta.dev(), meta.ino(), meta.uid()) != root || meta.mode() & 0o022 != 0 {
            return Err("config directory replaced");
        }
        let mut options = cap_std::fs::OpenOptions::new();
        options
            .read(true)
            .follow(FollowSymlinks::No)
            .custom_flags(libc::O_NONBLOCK);
        let file = cap_std::fs::Dir::from_std_file(parent)
            .open_with(path.file_name().ok_or("missing config file")?, &options)
            .map_err(|_| UNREADABLE)?
            .into_std();
        let metadata = || {
            file.metadata()
                .map_err(|_| UNREADABLE)
                .and_then(|m| stamp(&m, root))
        };
        if metadata()? != expected {
            return Err("unstable config");
        }
        let mut text = Vec::new();
        (&file)
            .take(MAX_BYTES + 1)
            .read_to_end(&mut text)
            .map_err(|_| UNREADABLE)?;
        if text.len() as u64 != expected.size || metadata()? != expected {
            return Err("unstable config");
        }
        Self::parse(std::str::from_utf8(&text).map_err(|_| "invalid TOML")?)
    }

    fn parse(text: &str) -> Check<Self> {
        let mut table = toml::from_str::<toml::Table>(text).map_err(|_| "invalid TOML")?;
        if table
            .get("schema_version")
            .and_then(toml::Value::as_integer)
            != Some(i64::from(
                zeroclaw_config::migration::CURRENT_SCHEMA_VERSION,
            ))
        {
            return Err("current schema required");
        }
        let mut values = BTreeMap::new();
        for &(prefix, fields) in SECTIONS {
            if let Some(section) = table.get_mut(prefix).and_then(toml::Value::as_table_mut) {
                Self::extract(&mut values, section, prefix, fields)?;
                if section.is_empty() {
                    table.remove(prefix);
                }
            }
        }
        if let Some(profiles) = table
            .get_mut("runtime_profiles")
            .and_then(toml::Value::as_table_mut)
        {
            for (alias, profile) in profiles.iter_mut() {
                if plain_alias(alias)
                    && let Some(section) = profile.as_table_mut()
                {
                    Self::extract(
                        &mut values,
                        section,
                        &format!("runtime_profiles.{alias}"),
                        PROFILE_FIELDS,
                    )?;
                }
            }
        }
        let masked = toml::to_string(&table).map_err(|_| "unsupported TOML")?;
        Ok(Self {
            remainder: Sha256::digest(masked.as_bytes()).into(),
            values,
        })
    }

    /// A setting the file leaves out still means what the daemon `loaded`.
    fn matches_live(&self, current: &Config, loaded: &BTreeMap<String, String>) -> bool {
        let left_out = loaded
            .iter()
            .filter(|(path, _)| !self.values.contains_key(*path));
        self.values.iter().chain(left_out).all(|(path, value)| {
            current.prop_is_env_overridden(path)
                || current
                    .get_prop(path)
                    .as_ref()
                    .is_ok_and(|active| active == value)
        })
    }
}

struct Observer {
    path: PathBuf,
    root: Directory,
    seen: Stamp,
    revision: ConfigRevision,
    loaded: BTreeMap<String, String>,
    /// The values in force at `revision`. A refused file moves `prior` but not
    /// these, so they alone show which settings another writer has changed.
    live: BTreeMap<String, String>,
    prior: Sample,
}

// Finish preparation, including every typed lookup and filesystem read,
// before taking the writer. Only a changed candidate needs to travel with it.
enum Observation {
    Unchanged,
    /// The file disagrees with the running config.
    Stale,
    Update(Box<Config>),
}

impl Observer {
    fn arm(path: PathBuf, authority: &LiveConfigAuthority) -> Check<Self> {
        let root = directory(&path)?;
        let seen = identity(&path, root)?;
        let sample = Sample::load(&path, root, seen)?;
        let live = authority.live_handle();
        let current = live.read();
        let loaded = running(&current);
        if !sample.matches_live(&current, &loaded) {
            return Err("file differs at startup");
        }
        Ok(Self {
            path,
            root,
            seen,
            revision: current.revision(),
            live: loaded.clone(),
            loaded,
            prior: sample,
        })
    }

    async fn stamp(&self) -> Check<Stamp> {
        let path = self.path.clone();
        let root = self.root;
        tokio::task::spawn_blocking(move || identity(&path, root))
            .await
            .map_err(|_| "config observation interrupted")?
    }

    async fn refresh(&mut self, authority: &LiveConfigAuthority, expected: Stamp) -> Check<()> {
        let path = self.path.clone();
        let root = self.root;
        let sample = tokio::task::spawn_blocking(move || Sample::load(&path, root, expected))
            .await
            .map_err(|_| "config read interrupted")??;
        // A newer publication does not prove an unrelated change on disk
        // came from that writer. Only a new generation can re-arm this digest.
        if sample.remainder != self.prior.remainder {
            return Err("unsupported or mixed edit");
        }
        if self
            .prior
            .values
            .keys()
            .any(|key| !sample.values.contains_key(key))
        {
            return Err("removed setting");
        }
        let (config, revision) = authority.live_handle().snapshot_with_revision();
        let mut live = running(&config);
        let mut candidate = Box::new(config);
        let mut changed = false;
        let mut check_intervals = false;
        for (key, value) in &sample.values {
            if self.prior.values.get(key) == Some(value) {
                continue;
            }
            // Ignore unchanged environment injections, but always report
            // attempts to change their on-disk values, even across a save.
            if candidate.prop_is_env_overridden(key) {
                return Err("environment owns setting");
            }
            // Once another writer has moved a setting, an older file cannot
            // replace that value. Edits to the other settings still count.
            if live.get(key) != self.live.get(key) {
                continue;
            }
            // Exact lookup before the setter also requires the profile to
            // exist in the running config. Never materialize a new alias.
            let active = live.get(key).ok_or("missing setting")?;
            if active == value {
                continue;
            }
            if active == "0"
                && key != "reliability.scheduler_retries"
                && !key.ends_with(".keep_tool_context_turns")
            {
                return Err("reserved zero setting");
            }
            candidate
                .set_prop(key, value)
                .map_err(|_| "invalid setting")?;
            changed = true;
            check_intervals |= matches!(
                key.as_str(),
                "heartbeat.min_interval_minutes"
                    | "heartbeat.max_interval_minutes"
                    | "heartbeat.interval_minutes"
                    | "heartbeat.adaptive"
            );
        }
        // Publishing only the settings that changed would pair a rejected
        // reading with another writer's value, so the whole file has to agree.
        // Settle that first, because a mix of both writers is nobody's range.
        let observation = if !sample.matches_live(&candidate, &self.loaded) {
            Observation::Stale
        } else if changed {
            let hb = &candidate.heartbeat;
            if check_intervals
                && (hb.min_interval_minutes == 0
                    || hb.min_interval_minutes > hb.max_interval_minutes)
            {
                return Err("invalid heartbeat interval range");
            }
            candidate.validate().map_err(|_| "validation failed")?;
            live = running(&candidate);
            Observation::Update(candidate)
        } else {
            Observation::Unchanged
        };
        // A failed check here also means "look again". Reported as a refusal,
        // it would be tied to a stamp that is unchanged once the cause clears.
        if self.stamp().await != Ok(expected) {
            return Err("unstable config");
        }
        self.finish(authority, expected, sample, revision, live, observation)
    }

    fn finish(
        &mut self,
        authority: &LiveConfigAuthority,
        expected: Stamp,
        sample: Sample,
        revision: ConfigRevision,
        live: BTreeMap<String, String>,
        observation: Observation,
    ) -> Check<()> {
        use futures_util::FutureExt;
        // Finish all filesystem work before admission. If a writer holds the
        // lock, resample after it finishes rather than queuing a stale value.
        let commit = authority
            .begin_config_commit()
            .now_or_never()
            .ok_or("writer busy")?
            .map_err(|_| "generation closing")?;
        if commit.published_revision() != revision {
            return Err("writer busy");
        }
        match observation {
            Observation::Stale => {
                // Quarantine the readings which lost to a concurrent writer,
                // once. A later deliberate edit may proceed without replaying
                // them. An edit to a setting no writer moved stays pending
                // until the file agrees.
                if self.revision != revision {
                    for (key, value) in sample.values {
                        if live.get(&key) != self.live.get(&key) {
                            self.prior.values.insert(key, value);
                        }
                    }
                    self.live = live;
                    self.revision = revision;
                    self.seen = expected;
                }
                return Err("concurrent edit");
            }
            Observation::Update(candidate) => {
                let next = commit
                    .next_revision()
                    .map_err(|_| "no available revision")?;
                commit
                    .publish(next, *candidate)
                    .map_err(|_| "config publication failed")?;
            }
            Observation::Unchanged => {}
        }
        self.revision = commit.published_revision();
        self.live = live;
        self.prior = sample;
        self.seen = expected;
        Ok(())
    }
}

// Only supervise the file the daemon itself loaded. Arm before clients can
// write. A rejected file stays on disk for the operator to repair.
pub(super) async fn start(
    authority: LiveConfigAuthority,
    config: &Config,
    cancel: tokio_util::sync::CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    if config.loaded_from.as_ref() != Some(&config.config_path) {
        return None;
    }
    let path = config.config_path.clone();
    let baseline = authority.clone();
    let armed = tokio::task::spawn_blocking(move || Observer::arm(path, &baseline))
        .await
        .map_err(|_| "config observation interrupted")
        .and_then(|result| result);
    let mut observer = match armed {
        Ok(observer) => observer,
        Err(reason) => {
            let path = &config.config_path;
            let command = match reason {
                WRITABLE_DIR => path.parent().map(|dir| remedy_command("chmod 700", dir)),
                WRITABLE_FILE => Some(remedy_command("chmod 600", path)),
                _ => None,
            };
            let message = match command {
                Some(command) => format!(
                    "Live edits to config.toml are off ({reason}). Run `{command}`, then reload or restart the daemon."
                ),
                None => format!(
                    "Live edits to config.toml are off for {} ({reason}).",
                    path.display()
                ),
            };
            warn(reason, &message);
            return None;
        }
    };
    Some(zeroclaw_spawn::spawn!(async move {
        // The last refusal logged, so an unchanged file is reported once.
        let mut refused: Option<(Check<Stamp>, ConfigRevision, &'static str)> = None;
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
            let stamp = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                stamp = observer.stamp() => stamp,
            };
            let revision = authority.published_revision();
            if stamp == Ok(observer.seen) && revision == observer.revision {
                refused = None;
                continue;
            }
            if refused.is_some_and(|(file, at, reason)| {
                (file, at) == (stamp, revision) && reason != UNREADABLE
            }) {
                continue;
            }
            // Only act on a stable replacement. A second edit resets the wait.
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
            let result = match stamp {
                Ok(expected) => tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    result = observer.refresh(&authority, expected) => result,
                },
                Err(reason) => Err(reason),
            };
            match result {
                Ok(()) => refused = None,
                Err("generation closing") => return,
                Err("writer busy" | "unstable config") => {}
                Err(reason) => {
                    // Another writer's publication is worth a second look at
                    // the file, but not a second line in the log.
                    if refused.is_none_or(|(file, _, logged)| (file, logged) != (stamp, reason)) {
                        warn(
                            reason,
                            "Disk config change not applied. Review config.toml before requesting a daemon reload.",
                        );
                    }
                    refused = Some((stamp, authority.published_revision(), reason));
                }
            }
        }
    }))
}

fn warn(reason: &'static str, message: &str) {
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(serde_json::json!({"reason": reason})),
        message
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "schema_version = 4\n[pacing]\nstep_timeout_secs = 45\n[scheduler]\nmax_tasks = 64\nmax_concurrent = 4\n";

    /// The observer refuses a group-writable path, which some umasks create.
    fn private(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn fixture() -> (tempfile::TempDir, LiveConfigAuthority, Observer) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, CONFIG).unwrap();
        private(tmp.path(), 0o700);
        private(&path, 0o600);
        let mut config = Config {
            config_path: path.clone(),
            data_dir: tmp.path().join("data"),
            ..Config::default()
        };
        config.pacing.step_timeout_secs = Some(45);
        let authority = LiveConfigAuthority::for_tests(config);
        let observer = Observer::arm(path, &authority).unwrap();
        (tmp, authority, observer)
    }

    async fn save(
        watcher: &mut Observer,
        authority: &LiveConfigAuthority,
        text: &str,
    ) -> Check<()> {
        std::fs::write(&watcher.path, text).unwrap();
        let saved = identity(&watcher.path, watcher.root).unwrap();
        watcher.refresh(authority, saved).await
    }

    fn render(settings: &BTreeMap<String, String>) -> String {
        settings
            .iter()
            .fold("schema_version = 4\n".to_owned(), |text, (key, value)| {
                text + &format!("{key} = {value}\n")
            })
    }

    /// A daemon started from a file that names every watched setting.
    fn named_fixture() -> (
        tempfile::TempDir,
        LiveConfigAuthority,
        Observer,
        BTreeMap<String, String>,
    ) {
        let (tmp, authority, watcher) = fixture();
        let mut config = authority.snapshot_config();
        config
            .runtime_profiles
            .insert("work".into(), Default::default());
        let settings: BTreeMap<_, _> = SECTIONS
            .iter()
            .copied()
            .chain([("runtime_profiles.work", PROFILE_FIELDS)])
            .flat_map(|(section, fields)| fields.iter().map(move |f| format!("{section}.{f}")))
            .map(|key| {
                let value = match key.as_str() {
                    "heartbeat.adaptive" => "false",
                    "heartbeat.min_interval_minutes" => "10",
                    _ => "20",
                };
                config.set_prop(&key, value).unwrap();
                (key, value.to_owned())
            })
            .collect();
        std::fs::write(&watcher.path, render(&settings)).unwrap();
        let authority = LiveConfigAuthority::for_tests(config);
        let observer = Observer::arm(watcher.path.clone(), &authority).unwrap();
        (tmp, authority, observer, settings)
    }

    #[tokio::test]
    async fn disk_updates_keep_special_values_opaque_and_skip_unchanged_defaults() {
        let (_tmp, authority, _) = fixture();
        let mut config = authority.snapshot_config();
        config.heartbeat.task_timeout_secs = 0;
        let path = config.config_path.clone();
        let text = format!("{CONFIG}\n[heartbeat]\ntask_timeout_secs = 0\n");
        std::fs::write(&path, &text).unwrap();
        let owner = LiveConfigAuthority::for_tests(config);
        let mut watcher = Observer::arm(path.clone(), &owner).unwrap();
        let original = owner.published_revision();
        let no_op = format!("{text}adaptive = false\n");
        std::fs::write(&path, &no_op).unwrap();
        watcher
            .refresh(&owner, identity(&path, watcher.root).unwrap())
            .await
            .unwrap();
        assert_eq!(original, owner.published_revision());
        let mixed = no_op.replace("45", "90").replace("secs = 0", "secs = 100");
        std::fs::write(&path, mixed).unwrap();
        assert!(
            watcher
                .refresh(&owner, identity(&path, watcher.root).unwrap())
                .await
                .is_err()
        );
        assert_eq!(original, owner.published_revision());
        std::fs::write(&path, no_op.replace("45", "90")).unwrap();
        watcher
            .refresh(&owner, identity(&path, watcher.root).unwrap())
            .await
            .unwrap();
        assert_eq!(owner.snapshot_config().heartbeat.task_timeout_secs, 0);
        assert_eq!(owner.snapshot_config().pacing.step_timeout_secs, Some(90));
    }

    #[test]
    fn disk_updates_preserve_alias_boundaries_and_numeric_bounds() {
        for alias in ["", "worker.team", "worker[0]", "*", "a b"] {
            let baseline =
                format!("{CONFIG}\n[runtime_profiles.\"{alias}\"]\nmax_history_messages = 1");
            let changed = baseline.replace("messages = 1", "messages = 2");
            assert_ne!(
                Sample::parse(&baseline).unwrap().remainder,
                Sample::parse(&changed).unwrap().remainder
            );
        }
        let oversized = CONFIG.replace("45", "4294967296");
        assert!(Sample::parse(&oversized).is_err());
        assert!(Sample::parse(&format!("{CONFIG}\n[heartbeat]\nadaptive = 1")).is_err());
        assert!(Sample::parse(&CONFIG.replace("45", "-1")).is_err());
        assert!(Sample::parse(&CONFIG.replace("45", "true")).is_err());
        let scalar = Sample::parse(CONFIG).unwrap();
        let mut config = Config::default();
        assert!(!scalar.matches_live(&config, &running(&config)));
        config.pacing.step_timeout_secs = Some(45);
        assert!(scalar.matches_live(&config, &running(&config)));
    }

    #[tokio::test]
    async fn disk_updates_require_a_live_profile_before_adding_optional_fields() {
        let (_tmp, previous, _) = fixture();
        let mut config = previous.snapshot_config();
        config.pacing.step_timeout_secs = None;
        let path = config.config_path.clone();
        let text = "schema_version = 4\n[runtime_profiles.worker]\n";
        std::fs::write(&path, text).unwrap();
        let owner = LiveConfigAuthority::for_tests(config);
        let mut watcher = Observer::arm(path.clone(), &owner).unwrap();
        let mixed = format!("{text}max_history_messages = 7\n[pacing]\nstep_timeout_secs = 90\n");
        std::fs::write(&path, mixed).unwrap();
        let stamp = identity(&path, watcher.root).unwrap();
        assert_eq!(watcher.refresh(&owner, stamp).await, Err("missing setting"));
        assert_eq!(owner.snapshot_config().pacing.step_timeout_secs, None);
        std::fs::write(&path, format!("{text}[pacing]\nstep_timeout_secs = 90\n")).unwrap();
        let stamp = identity(&path, watcher.root).unwrap();
        watcher.refresh(&owner, stamp).await.unwrap();
        assert_eq!(owner.snapshot_config().pacing.step_timeout_secs, Some(90));
    }

    #[tokio::test]
    async fn disk_updates_reserved_zero_crossing_requires_rearming_after_writer() {
        let (_tmp, owner, mut watcher) = fixture();
        let mut state = owner.snapshot_config();
        state.heartbeat.task_timeout_secs = 0;
        let published = owner.publish_for_test(state);
        let saved = format!("{CONFIG}\n[heartbeat]\ntask_timeout_secs = 0\n");
        std::fs::write(&watcher.path, &saved).unwrap();
        let observed = identity(&watcher.path, watcher.root).unwrap();
        assert_eq!(
            watcher.refresh(&owner, observed).await,
            Err("unsupported or mixed edit")
        );
        assert_eq!(owner.published_revision(), published);
        let mut rearmed = Observer::arm(watcher.path.clone(), &owner).unwrap();
        std::fs::write(&watcher.path, saved.replace("45", "90")).unwrap();
        let observed = identity(&watcher.path, watcher.root).unwrap();
        rearmed.refresh(&owner, observed).await.unwrap();
        assert_eq!(owner.snapshot_config().pacing.step_timeout_secs, Some(90));
        assert_eq!(owner.snapshot_config().heartbeat.task_timeout_secs, 0);
    }

    #[tokio::test]
    async fn disk_updates_refuse_omitted_zero_and_protected_keys() {
        for protected in [false, true] {
            let (_tmp, authority, _) = fixture();
            let mut cfg = authority.snapshot_config();
            let path = cfg.config_path.clone();
            if protected {
                cfg.env_overridden_paths
                    .insert("heartbeat.task_timeout_secs".into());
            } else {
                cfg.heartbeat.task_timeout_secs = 0;
            }
            let owner = LiveConfigAuthority::for_tests(cfg);
            let mut watcher = Observer::arm(path.clone(), &owner).unwrap();
            let edit = format!(
                "{}\n[heartbeat]\ntask_timeout_secs = 80",
                CONFIG.replace("45", "90")
            );
            std::fs::write(&path, edit).unwrap();
            let result = watcher
                .refresh(&owner, identity(&path, watcher.root).unwrap())
                .await;
            let reason = if protected {
                "environment owns setting"
            } else {
                "reserved zero setting"
            };
            assert_eq!(result, Err(reason));
            assert_eq!(owner.snapshot_config().pacing.step_timeout_secs, Some(45));
        }
    }

    #[tokio::test]
    async fn disk_updates_can_raise_zero_retries_and_context_retention() {
        let (_tmp, owner, _) = fixture();
        let mut cfg = owner.snapshot_config();
        cfg.reliability.scheduler_retries = 0;
        cfg.runtime_profiles
            .entry("worker".into())
            .or_default()
            .keep_tool_context_turns = Some(0);
        let path = cfg.config_path.clone();
        let text = format!(
            "{CONFIG}\n[reliability]\nscheduler_retries = 0\n[runtime_profiles.worker]\nkeep_tool_context_turns = 0\n"
        );
        std::fs::write(&path, &text).unwrap();
        let owner = LiveConfigAuthority::for_tests(cfg);
        let mut watcher = Observer::arm(path.clone(), &owner).unwrap();
        std::fs::write(&path, text.replace("= 0", "= 2")).unwrap();
        watcher
            .refresh(&owner, identity(&path, watcher.root).unwrap())
            .await
            .unwrap();
        let config = owner.snapshot_config();
        assert_eq!(config.reliability.scheduler_retries, 2);
        assert_eq!(
            config.runtime_profiles["worker"].keep_tool_context_turns,
            Some(2)
        );
    }

    #[tokio::test]
    async fn disk_updates_validate_an_entire_interval_pair() {
        let (_tmp, owner, mut watcher) = fixture();
        let path = watcher.path.clone();
        let change = |min, max| {
            format!(
                "{CONFIG}\n[heartbeat]\nmin_interval_minutes = {min}\nmax_interval_minutes = {max}\n"
            )
        };
        std::fs::write(&path, change(99, 8)).unwrap();
        assert_eq!(
            watcher
                .refresh(&owner, identity(&path, watcher.root).unwrap())
                .await,
            Err("invalid heartbeat interval range")
        );
        for (min, max) in [(9, 12), (2, 4), (7, 7), (1, u32::MAX)] {
            std::fs::write(&path, change(min, max)).unwrap();
            watcher
                .refresh(&owner, identity(&path, watcher.root).unwrap())
                .await
                .unwrap();
            let hb = owner.snapshot_config().heartbeat;
            assert_eq!(
                (hb.min_interval_minutes, hb.max_interval_minutes),
                (min, max)
            );
        }
    }

    #[tokio::test]
    async fn disk_updates_check_one_sided_bounds_and_preserve_other_settings() {
        let (_tmp, owner, mut watcher) = fixture();
        let before = owner.published_revision();
        for field in ["max_interval_minutes = 2", "min_interval_minutes = 121"] {
            std::fs::write(&watcher.path, format!("{CONFIG}\n[heartbeat]\n{field}")).unwrap();
            let stamp = identity(&watcher.path, watcher.root).unwrap();
            assert_eq!(
                watcher.refresh(&owner, stamp).await,
                Err("invalid heartbeat interval range")
            );
            assert_eq!(owner.published_revision(), before);
        }
        for (min, max) in [(9, 2), (0, 8), (0, 0)] {
            let mut config = owner.snapshot_config();
            config.heartbeat.min_interval_minutes = min;
            config.heartbeat.max_interval_minutes = max;
            std::fs::write(&watcher.path, CONFIG).unwrap();
            let active = LiveConfigAuthority::for_tests(config);
            let mut probe = Observer::arm(watcher.path.clone(), &active).unwrap();
            let updated = CONFIG.replace("45", "90");
            std::fs::write(&probe.path, &updated).unwrap();
            let stamp = identity(&probe.path, probe.root).unwrap();
            probe.refresh(&active, stamp).await.unwrap();
            assert_eq!(active.snapshot_config().pacing.step_timeout_secs, Some(90));
            std::fs::write(
                &probe.path,
                format!("{updated}\n[heartbeat]\nadaptive = true"),
            )
            .unwrap();
            let stamp = identity(&probe.path, probe.root).unwrap();
            assert_eq!(
                probe.refresh(&active, stamp).await,
                Err("invalid heartbeat interval range")
            );
            assert!(!active.snapshot_config().heartbeat.adaptive);
        }
    }

    #[tokio::test]
    async fn disk_updates_report_env_drift_even_after_a_supervised_save() {
        let (_tmp, owner, _) = fixture();
        let mut config = owner.snapshot_config();
        let path = config.config_path.clone();
        config.pacing.step_timeout_secs = Some(70);
        config
            .env_overridden_paths
            .insert("pacing.step_timeout_secs".into());
        let active = LiveConfigAuthority::for_tests(config.clone());
        let mut watcher = Observer::arm(path.clone(), &active).unwrap();
        config.scheduler.max_tasks = 16;
        let updated = active.publish_for_test(config);
        let saved = CONFIG.replace("64", "16");
        std::fs::write(&path, saved.replace("45", "90")).unwrap();
        let stamp = identity(&path, watcher.root).unwrap();
        assert_eq!(
            watcher.refresh(&active, stamp).await,
            Err("environment owns setting")
        );
        assert_eq!(active.published_revision(), updated);
        assert_eq!(active.snapshot_config().pacing.step_timeout_secs, Some(70));
        std::fs::write(&path, &saved).unwrap();
        let stamp = identity(&path, watcher.root).unwrap();
        watcher.refresh(&active, stamp).await.unwrap();
        std::fs::write(&path, saved.replace("16", "12")).unwrap();
        let stamp = identity(&path, watcher.root).unwrap();
        watcher.refresh(&active, stamp).await.unwrap();
        assert_eq!(active.snapshot_config().scheduler.max_tasks, 12);
    }

    #[tokio::test]
    async fn disk_updates_publish_worker_settings_as_a_single_revision() {
        let (_tmp, authority, mut watcher) = fixture();
        let before = authority.published_revision();
        let edit = format!(
            r#"{CONFIG}
max_run_history = 19
[reliability]
scheduler_poll_secs = 31
scheduler_retries = 0
[heartbeat]
interval_minutes = 42
adaptive = true
min_interval_minutes = 8
max_interval_minutes = 99
max_run_history = 20
task_timeout_secs = 100
[knowledge]
max_nodes = 620
[observability]
log_persistence_max_entries = 250
"#
        );
        std::fs::write(&watcher.path, &edit).unwrap();
        let stamp = identity(&watcher.path, watcher.root).unwrap();
        watcher.refresh(&authority, stamp).await.unwrap();
        let latest = authority.snapshot_config();
        assert_eq!(latest.scheduler.max_run_history, 19);
        assert_eq!(latest.reliability.scheduler_poll_secs, 31);
        assert_eq!(latest.reliability.scheduler_retries, 0);
        assert_eq!(latest.heartbeat.interval_minutes, 42);
        assert!(latest.heartbeat.adaptive);
        assert_eq!(latest.heartbeat.min_interval_minutes, 8);
        assert_eq!(latest.heartbeat.max_interval_minutes, 99);
        assert_eq!(latest.heartbeat.max_run_history, 20);
        assert_eq!(latest.heartbeat.task_timeout_secs, 100);
        assert_eq!(latest.knowledge.max_nodes, 620);
        assert_eq!(latest.observability.log_persistence_max_entries, 250);
        Observer::arm(watcher.path.clone(), &authority).unwrap();
        assert_eq!(
            authority.published_revision().sequence(),
            before.sequence() + 1
        );
        assert_eq!(std::fs::read_to_string(&watcher.path).unwrap(), edit);
    }

    #[tokio::test]
    async fn disk_updates_refuse_a_writer_between_readback_and_admission() {
        let (_tmp, owner, mut watcher) = fixture();
        let prior = watcher.revision;
        let edit = CONFIG.replace("45", "90");
        std::fs::write(&watcher.path, &edit).unwrap();
        let sample = Sample::parse(&edit).unwrap();
        let mut candidate = Box::new(owner.snapshot_config());
        candidate.pacing.step_timeout_secs = Some(90);
        let observed = watcher.stamp().await.unwrap();
        let mut newer = owner.snapshot_config();
        newer.pacing.step_timeout_secs = Some(75);
        let latest = owner.publish_for_test(newer);
        assert_eq!(
            watcher.finish(
                &owner,
                observed,
                sample,
                prior,
                watcher.live.clone(),
                Observation::Update(candidate)
            ),
            Err("writer busy")
        );
        assert_eq!(owner.published_revision(), latest);
        assert_eq!(owner.snapshot_config().pacing.step_timeout_secs, Some(75));
        assert_eq!(watcher.revision, prior);
    }

    #[tokio::test]
    async fn disk_updates_quarantine_mixed_superseded_values_and_recover() {
        let (_tmp, owner, mut watcher) = fixture();
        let mut state = owner.snapshot_config();
        state.heartbeat.interval_minutes = 25;
        state.knowledge.max_nodes = 500;
        let newer = owner.publish_for_test(state);
        let mixed =
            format!("{CONFIG}\n[heartbeat]\ninterval_minutes = 25\n[knowledge]\nmax_nodes = 620\n");
        std::fs::write(&watcher.path, &mixed).unwrap();
        let stamp = identity(&watcher.path, watcher.root).unwrap();
        assert_eq!(watcher.refresh(&owner, stamp).await, Err("concurrent edit"));
        assert_eq!(owner.published_revision(), newer);
        assert_eq!(owner.snapshot_config().knowledge.max_nodes, 500);
        // An identical rewrite cannot be distinguished from an editor touching
        // metadata or adding a comment. Never replay the stale value silently.
        for stale in [mixed.clone(), mixed.replace("45", "90")] {
            std::fs::write(&watcher.path, stale).unwrap();
            let stamp = identity(&watcher.path, watcher.root).unwrap();
            assert_eq!(watcher.refresh(&owner, stamp).await, Err("concurrent edit"));
            assert_eq!(owner.published_revision(), newer);
            assert_eq!(owner.snapshot_config().knowledge.max_nodes, 500);
        }
        std::fs::write(
            &watcher.path,
            mixed.replace("620", "621").replace("45", "90"),
        )
        .unwrap();
        let stamp = identity(&watcher.path, watcher.root).unwrap();
        watcher.refresh(&owner, stamp).await.unwrap();
        assert_eq!(owner.snapshot_config().knowledge.max_nodes, 621);
        assert_eq!(owner.snapshot_config().pacing.step_timeout_secs, Some(90));
    }

    #[tokio::test]
    async fn disk_updates_follow_published_scalar_edits_and_reject_mixed_input() {
        let (_tmp, authority, mut watcher) = fixture();
        let mut config = authority.snapshot_config();
        config.heartbeat.interval_minutes = 25;
        let committed = authority.publish_for_test(config);
        let saved = format!("{CONFIG}\n[heartbeat]\ninterval_minutes = 25\n");
        std::fs::write(&watcher.path, &saved).unwrap();
        let stamp = identity(&watcher.path, watcher.root).unwrap();
        watcher.refresh(&authority, stamp).await.unwrap();
        assert_eq!(authority.published_revision(), committed);
        let edit = saved.replace("25", "36");
        for suffix in [
            "enabled = true",
            "target = 'chat'",
            "adaptive = 1",
            "[reliability]\nscheduler_retries = -1",
            "[knowledge]\nmax_nodes = 0",
            "[cost]\ndaily_limit_usd = 6",
            "[runtime_profiles.new]\nmax_history_messages = 9",
        ] {
            std::fs::write(&watcher.path, format!("{edit}{suffix}\n")).unwrap();
            let stamp = identity(&watcher.path, watcher.root).unwrap();
            assert!(
                watcher.refresh(&authority, stamp).await.is_err(),
                "{suffix}"
            );
            assert_eq!(authority.published_revision(), committed);
        }
        std::fs::write(&watcher.path, &edit).unwrap();
        let stamp = identity(&watcher.path, watcher.root).unwrap();
        watcher.refresh(&authority, stamp).await.unwrap();
        assert_eq!(authority.snapshot_config().heartbeat.interval_minutes, 36);
    }

    #[tokio::test]
    async fn disk_updates_refresh_existing_runtime_profile_only() {
        let (_tmp, authority, _old) = fixture();
        let mut config = authority.snapshot_config();
        config
            .runtime_profiles
            .insert("work".into(), Default::default());
        let path = config.config_path.clone();
        let text = format!("{CONFIG}\n[runtime_profiles.work]\n");
        std::fs::write(&path, &text).unwrap();
        let authority = LiveConfigAuthority::for_tests(config);
        let mut watcher = Observer::arm(path.clone(), &authority).unwrap();
        let updated = format!(
            "{text}max_history_messages = 12\nmax_system_prompt_chars = 6000\nmax_tool_result_chars = 512\nkeep_tool_context_turns = 0\nmemory_recall_limit = 4\n"
        );
        std::fs::write(&path, &updated).unwrap();
        watcher
            .refresh(&authority, identity(&path, watcher.root).unwrap())
            .await
            .unwrap();
        let config = authority.snapshot_config();
        let profile = &config.runtime_profiles["work"];
        assert_eq!(profile.max_history_messages, Some(12));
        assert_eq!(profile.max_system_prompt_chars, Some(6000));
        assert_eq!(profile.max_tool_result_chars, Some(512));
        assert_eq!(profile.keep_tool_context_turns, Some(0));
        assert_eq!(profile.memory_recall_limit, Some(4));
        Observer::arm(path.clone(), &authority).unwrap();
        let valid = updated.replace("messages = 12", "messages = 11");
        let before = authority.published_revision();
        for suffix in [
            "max_actions_per_hour = 40",
            "max_tool_iterations = 60",
            "[runtime_profiles.other]\nmax_history_messages = 9",
        ] {
            std::fs::write(&path, format!("{valid}{suffix}\n")).unwrap();
            assert_eq!(
                watcher
                    .refresh(&authority, identity(&path, watcher.root).unwrap())
                    .await,
                Err("unsupported or mixed edit")
            );
            assert_eq!(authority.published_revision(), before);
        }
        std::fs::write(&path, &valid).unwrap();
        watcher
            .refresh(&authority, identity(&path, watcher.root).unwrap())
            .await
            .unwrap();
        assert_eq!(
            authority.snapshot_config().runtime_profiles["work"].max_history_messages,
            Some(11)
        );
        std::fs::write(&path, text).unwrap();
        assert_eq!(
            watcher
                .refresh(&authority, identity(&path, watcher.root).unwrap())
                .await,
            Err("removed setting")
        );
    }

    #[tokio::test]
    async fn disk_updates_commit_one_revision_and_refuse_mixed_or_removed_fields() {
        let (_tmp, authority, mut watcher) = fixture();
        let first = authority.published_revision();
        for invalid in [
            "schema_version = 4\n[pacing".to_string(),
            CONFIG.replace("version = 4", "version = 3"),
            CONFIG.replace("45", "-1"),
            CONFIG.replace("45", "0"),
            CONFIG.replace("45", "false"),
            CONFIG.replace("45", "90").replace("max_tasks = 64", ""),
            CONFIG.replace("45", "90") + "\n[scheduler.extra]\nkey = 7",
        ] {
            std::fs::write(&watcher.path, &invalid).unwrap();
            let observed = identity(&watcher.path, watcher.root).unwrap();
            assert!(
                watcher.refresh(&authority, observed).await.is_err(),
                "{invalid}"
            );
            assert_eq!(authority.published_revision(), first);
            assert_eq!(
                authority.snapshot_config().pacing.step_timeout_secs,
                Some(45)
            );
            assert_eq!(std::fs::read_to_string(&watcher.path).unwrap(), invalid);
        }
        let edited = CONFIG
            .replace("45", "90")
            .replace("64", "20")
            .replace("concurrent = 4", "concurrent = 2");
        std::fs::write(&watcher.path, &edited).unwrap();
        let observed = identity(&watcher.path, watcher.root).unwrap();
        watcher.refresh(&authority, observed).await.unwrap();
        watcher.refresh(&authority, observed).await.unwrap();
        let latest = authority.snapshot_config();
        assert_eq!(latest.scheduler.max_tasks, 20);
        assert_eq!(latest.scheduler.max_concurrent, 2);
        assert_eq!(latest.pacing.step_timeout_secs, Some(90));
        assert_eq!(
            authority.published_revision().sequence(),
            first.sequence() + 1
        );
        assert_eq!(std::fs::read_to_string(&watcher.path).unwrap(), edited);
    }

    #[tokio::test]
    async fn disk_updates_do_not_rearm_unsupported_data_after_another_writer() {
        let (_tmp, authority, mut watcher) = fixture();
        let original = watcher.revision;
        let writer = authority.lock_config_writer().await;
        std::fs::write(&watcher.path, CONFIG.replace("45", "30")).unwrap();
        let stamp = identity(&watcher.path, watcher.root).unwrap();
        assert_eq!(watcher.refresh(&authority, stamp).await, Err("writer busy"));
        drop(writer);
        assert_eq!(authority.published_revision(), original);
        let newer = authority.publish_for_test(authority.snapshot_config());
        let mixed = format!("{CONFIG}\n[gateway]\nport = 6300\n");
        for input in [&mixed, &mixed.replace("45", "99")] {
            std::fs::write(&watcher.path, input).unwrap();
            let stamp = identity(&watcher.path, watcher.root).unwrap();
            assert_eq!(
                watcher.refresh(&authority, stamp).await,
                Err("unsupported or mixed edit")
            );
        }
        assert_eq!(authority.published_revision(), newer);
        assert_eq!(
            authority.snapshot_config().pacing.step_timeout_secs,
            Some(45)
        );
    }

    #[tokio::test]
    async fn disk_updates_refuse_stale_input_and_environment_owned_values() {
        let (_tmp, authority, mut watcher) = fixture();
        let previous = watcher.seen;
        let replacement = watcher.path.with_extension("tmp");
        std::fs::write(&replacement, CONFIG.replace("45", "90")).unwrap();
        private(&replacement, 0o600);
        std::fs::rename(replacement, &watcher.path).unwrap();
        assert!(Sample::load(&watcher.path, watcher.root, previous).is_err());
        assert!(watcher.refresh(&authority, previous).await.is_err());
        let observed = identity(&watcher.path, watcher.root).unwrap();
        let mut newer = authority.snapshot_config();
        newer.pacing.step_timeout_secs = Some(31);
        let active = authority.publish_for_test(newer.clone());
        assert!(watcher.refresh(&authority, observed).await.is_err());
        assert_eq!(authority.published_revision(), active);
        assert_eq!(
            authority.snapshot_config().pacing.step_timeout_secs,
            Some(31)
        );
        std::fs::write(&watcher.path, CONFIG.replace("45", "80")).unwrap();
        let observed = identity(&watcher.path, watcher.root).unwrap();
        watcher.refresh(&authority, observed).await.unwrap();
        assert_eq!(
            authority.snapshot_config().pacing.step_timeout_secs,
            Some(80)
        );
        newer
            .env_overridden_paths
            .insert("pacing.step_timeout_secs".into());
        let protected = LiveConfigAuthority::for_tests(newer);
        let mut watcher = Observer::arm(watcher.path.clone(), &protected).unwrap();
        std::fs::write(&watcher.path, CONFIG.replace("45", "85")).unwrap();
        let observed = identity(&watcher.path, watcher.root).unwrap();
        assert_eq!(
            watcher.refresh(&protected, observed).await,
            Err("environment owns setting")
        );
        std::fs::write(
            &watcher.path,
            CONFIG.replace("45", "80").replace("64", "32"),
        )
        .unwrap();
        let observed = identity(&watcher.path, watcher.root).unwrap();
        watcher.refresh(&protected, observed).await.unwrap();
        assert_eq!(protected.snapshot_config().scheduler.max_tasks, 32);
        assert_eq!(
            protected.snapshot_config().pacing.step_timeout_secs,
            Some(31)
        );
    }

    #[tokio::test]
    async fn disk_updates_never_publish_part_of_a_conflicting_file() {
        let (_tmp, authority, mut watcher) = fixture();
        let pair = |tasks: usize, concurrent: usize| {
            CONFIG
                .replace("max_tasks = 64", &format!("max_tasks = {tasks}"))
                .replace(
                    "max_concurrent = 4",
                    &format!("max_concurrent = {concurrent}"),
                )
        };
        let limits = |authority: &LiveConfigAuthority| {
            let scheduler = authority.snapshot_config().scheduler;
            (scheduler.max_tasks, scheduler.max_concurrent)
        };
        std::fs::write(&watcher.path, pair(2, 2)).unwrap();
        let saved = identity(&watcher.path, watcher.root).unwrap();
        watcher.refresh(&authority, saved).await.unwrap();
        assert_eq!(limits(&authority), (2, 2));

        // Another writer raises one limit, then an editor saves the old pair.
        let mut newer = authority.snapshot_config();
        newer.scheduler.max_concurrent = 8;
        let active = authority.publish_for_test(newer);
        std::fs::write(&watcher.path, pair(2, 2)).unwrap();
        let saved = identity(&watcher.path, watcher.root).unwrap();
        assert_eq!(
            watcher.refresh(&authority, saved).await,
            Err("concurrent edit")
        );

        // The revision is unchanged from here on. Neither writer asked for 16
        // and 8, so an edit to the other limit cannot publish that pair.
        let partial = pair(16, 2);
        std::fs::write(&watcher.path, &partial).unwrap();
        let saved = identity(&watcher.path, watcher.root).unwrap();
        for _ in 0..2 {
            assert_eq!(
                watcher.refresh(&authority, saved).await,
                Err("concurrent edit")
            );
        }
        assert_eq!(authority.published_revision(), active);
        assert_eq!(limits(&authority), (2, 8));
        assert_eq!(std::fs::read_to_string(&watcher.path).unwrap(), partial);

        std::fs::write(&watcher.path, pair(16, 8)).unwrap();
        let saved = identity(&watcher.path, watcher.root).unwrap();
        watcher.refresh(&authority, saved).await.unwrap();
        assert_eq!(limits(&authority), (16, 8));
        assert_eq!(
            authority.published_revision().sequence(),
            active.sequence() + 1
        );
    }

    #[tokio::test]
    async fn disk_updates_keep_an_edit_pending_while_the_file_conflicts() {
        let pair = |tasks: usize, concurrent: usize| {
            CONFIG
                .replace("max_tasks = 64", &format!("max_tasks = {tasks}"))
                .replace(
                    "max_concurrent = 4",
                    &format!("max_concurrent = {concurrent}"),
                )
        };
        let limits = |authority: &LiveConfigAuthority| {
            let scheduler = authority.snapshot_config().scheduler;
            (scheduler.max_tasks, scheduler.max_concurrent)
        };
        // Another writer raises concurrency from 4 to 8. The first file sampled
        // after that already holds an edit to the other limit.
        for first_save in [pair(16, 4), pair(16, 8)] {
            let (_tmp, authority, mut watcher) = fixture();
            let mut newer = authority.snapshot_config();
            newer.scheduler.max_concurrent = 8;
            let active = authority.publish_for_test(newer);
            std::fs::write(&watcher.path, &first_save).unwrap();
            let saved = identity(&watcher.path, watcher.root).unwrap();
            let first = watcher.refresh(&authority, saved).await;
            if first_save == pair(16, 4) {
                assert_eq!(first, Err("concurrent edit"));
                assert_eq!(authority.published_revision(), active);
                assert_eq!(limits(&authority), (64, 8));
                std::fs::write(&watcher.path, pair(16, 8)).unwrap();
                let saved = identity(&watcher.path, watcher.root).unwrap();
                assert_eq!(watcher.refresh(&authority, saved).await, Ok(()));
            } else {
                assert_eq!(first, Ok(()));
            }
            assert_eq!(limits(&authority), (16, 8), "{first_save}");
            assert_eq!(
                authority.published_revision().sequence(),
                active.sequence() + 1
            );
        }
    }

    #[tokio::test]
    async fn disk_updates_hold_every_setting_to_the_same_conflict_rules() {
        let (_tmp, _, _, settings) = named_fixture();
        assert_eq!(settings.len(), 19);
        for key in settings.keys() {
            let other = if key == "knowledge.max_nodes" {
                "scheduler.max_tasks"
            } else {
                "knowledge.max_nodes"
            };
            let theirs = if key == "heartbeat.adaptive" {
                "true"
            } else {
                "19"
            };
            let (_tmp, authority, mut watcher, mut file) = named_fixture();
            let running = |key: &str| authority.snapshot_config().get_prop(key).unwrap();
            let mut newer = authority.snapshot_config();
            newer.set_prop(key, theirs).unwrap();
            let active = authority.publish_for_test(newer);

            // An editor saves the file as it was, with an edit to another
            // setting. Nobody wrote that edit beside the other writer's value.
            file.insert(other.to_owned(), "30".to_owned());
            let stale = render(&file);
            for _ in 0..2 {
                assert_eq!(
                    save(&mut watcher, &authority, &stale).await,
                    Err("concurrent edit"),
                    "{key}"
                );
            }
            assert_eq!(authority.published_revision(), active, "{key}");
            assert_eq!((running(key), running(other)), (theirs.into(), "20".into()));
            assert_eq!(std::fs::read_to_string(&watcher.path).unwrap(), stale);

            // The same edit publishes once the file has the other value.
            file.insert(key.clone(), theirs.to_owned());
            let agreed = save(&mut watcher, &authority, &render(&file)).await;
            assert_eq!(agreed, Ok(()), "{key}");
            assert_eq!((running(key), running(other)), (theirs.into(), "30".into()));
            assert_eq!(
                authority.published_revision().sequence(),
                active.sequence() + 1
            );
        }
    }

    #[tokio::test]
    async fn disk_updates_need_a_new_value_for_a_setting_another_writer_moved() {
        let (_tmp, _, _, settings) = named_fixture();
        // Every number. A boolean has no third value to offer.
        for key in settings.keys().filter(|key| !key.ends_with(".adaptive")) {
            let (_tmp, authority, mut watcher, mut file) = named_fixture();
            let running = |key: &str| authority.snapshot_config().get_prop(key).unwrap();
            let mut newer = authority.snapshot_config();
            newer.set_prop(key, "19").unwrap();
            let active = authority.publish_for_test(newer);

            // This edit lost to the other writer, so saving it again beside
            // some other change is not a request to publish it.
            file.insert(key.clone(), "18".to_owned());
            assert_eq!(
                save(&mut watcher, &authority, &render(&file)).await,
                Err("concurrent edit"),
                "{key}"
            );
            let other = if key == "reliability.scheduler_retries" {
                "scheduler.max_tasks"
            } else {
                "reliability.scheduler_retries"
            };
            file.insert(other.to_owned(), "30".to_owned());
            assert_eq!(
                save(&mut watcher, &authority, &render(&file)).await,
                Err("concurrent edit"),
                "{key}"
            );
            assert_eq!(authority.published_revision(), active, "{key}");
            assert_eq!((running(key), running(other)), ("19".into(), "20".into()));

            file.insert(key.clone(), "17".to_owned());
            let edited = save(&mut watcher, &authority, &render(&file)).await;
            assert_eq!(edited, Ok(()), "{key}");
            assert_eq!((running(key), running(other)), ("17".into(), "30".into()));
        }
    }

    #[tokio::test]
    async fn disk_updates_accept_a_correction_to_every_setting() {
        let (_tmp, _, _, settings) = named_fixture();
        for key in settings.keys().filter(|key| !key.ends_with(".adaptive")) {
            for left_out in [false, true] {
                let (_tmp, authority, mut watcher, mut file) = named_fixture();
                if left_out {
                    file.remove(key);
                    std::fs::write(&watcher.path, render(&file)).unwrap();
                    watcher = Observer::arm(watcher.path.clone(), &authority).unwrap();
                }
                let publish = |key: &str, value: &str| {
                    let mut newer = authority.snapshot_config();
                    newer.set_prop(key, value).unwrap();
                    authority.publish_for_test(newer)
                };
                publish(key, "19");
                assert_eq!(
                    save(&mut watcher, &authority, &render(&file)).await,
                    Err("concurrent edit"),
                    "{key}, left out: {left_out}"
                );
                // The other writer moves on to another setting. Nobody has
                // touched this one since the refusal, so a new value counts.
                let other = if key == "reliability.scheduler_retries" {
                    "scheduler.max_tasks"
                } else {
                    "reliability.scheduler_retries"
                };
                let moved = publish(other, "30");
                file.insert(other.to_owned(), "30".to_owned());
                file.insert(key.clone(), "17".to_owned());
                assert_eq!(
                    save(&mut watcher, &authority, &render(&file)).await,
                    Ok(()),
                    "{key}, left out: {left_out}"
                );
                let config = authority.snapshot_config();
                assert_eq!(config.get_prop(key).unwrap(), "17", "{key}");
                assert_eq!(config.get_prop(other).unwrap(), "30", "{key}");
                assert_eq!(
                    authority.published_revision().sequence(),
                    moved.sequence() + 1
                );
            }
        }
    }

    #[tokio::test]
    async fn disk_updates_settle_a_conflict_before_the_interval_range() {
        let (_tmp, authority, mut watcher) = fixture();
        let pair = |min, max| {
            format!(
                "{CONFIG}\n[heartbeat]\nmin_interval_minutes = {min}\nmax_interval_minutes = {max}\n"
            )
        };
        save(&mut watcher, &authority, &pair(5, 8)).await.unwrap();
        let mut newer = authority.snapshot_config();
        newer.heartbeat.min_interval_minutes = 7;
        let active = authority.publish_for_test(newer);
        // Each writer has a valid range. Only the mix of 7 and 6 is not.
        assert_eq!(
            save(&mut watcher, &authority, &pair(5, 6)).await,
            Err("concurrent edit")
        );
        assert_eq!(authority.published_revision(), active);
        assert_eq!(
            save(&mut watcher, &authority, &pair(7, 6)).await,
            Err("invalid heartbeat interval range")
        );
        save(&mut watcher, &authority, &pair(6, 6)).await.unwrap();
        let heartbeat = authority.snapshot_config().heartbeat;
        assert_eq!(
            (
                heartbeat.min_interval_minutes,
                heartbeat.max_interval_minutes
            ),
            (6, 6)
        );
    }

    #[tokio::test]
    async fn disk_updates_compare_settings_the_file_leaves_out() {
        let zero = format!("{CONFIG}\n[heartbeat]\ntask_timeout_secs = 0\n");
        let profile = format!("{CONFIG}\n[runtime_profiles.work]\n");
        for (file, key, theirs, named) in [
            (
                CONFIG,
                "heartbeat.interval_minutes",
                "25",
                Some("[heartbeat]\ninterval_minutes = 25\n"),
            ),
            (
                profile.as_str(),
                "runtime_profiles.work.max_history_messages",
                "12",
                Some("max_history_messages = 12\n"),
            ),
            // A reserved zero is not read as a value either.
            (zero.as_str(), "heartbeat.task_timeout_secs", "80", None),
        ] {
            let (_tmp, authority, watcher) = fixture();
            let mut config = authority.snapshot_config();
            config.heartbeat.task_timeout_secs = 0;
            config
                .runtime_profiles
                .insert("work".into(), Default::default());
            std::fs::write(&watcher.path, file).unwrap();
            let authority = LiveConfigAuthority::for_tests(config.clone());
            let mut watcher = Observer::arm(watcher.path.clone(), &authority).unwrap();
            config.set_prop(key, theirs).unwrap();
            let active = authority.publish_for_test(config);

            // An editor saves the file it opened before the other writer.
            let stale = file.replace("max_tasks = 64", "max_tasks = 16");
            for text in [stale.clone(), stale.replace("45", "90")] {
                assert_eq!(
                    save(&mut watcher, &authority, &text).await,
                    Err("concurrent edit"),
                    "{key}"
                );
                assert_eq!(authority.published_revision(), active, "{key}");
            }
            if let Some(named) = named {
                let agreed = format!("{stale}{named}");
                assert_eq!(
                    save(&mut watcher, &authority, &agreed).await,
                    Ok(()),
                    "{key}"
                );
                let config = authority.snapshot_config();
                assert_eq!(config.scheduler.max_tasks, 16);
                assert_eq!(config.get_prop(key).unwrap(), theirs);
            }
        }
    }

    #[tokio::test]
    async fn disk_updates_refuse_a_second_spelling_of_a_setting() {
        let (_tmp, authority, watcher) = fixture();
        let older = format!("{CONFIG}\n[observability]\nruntime_trace_max_entries = 300\n");
        std::fs::write(&watcher.path, &older).unwrap();
        let mut config = authority.snapshot_config();
        config.observability.log_persistence_max_entries = 300;
        let authority = LiveConfigAuthority::for_tests(config);
        let mut watcher = Observer::arm(watcher.path.clone(), &authority).unwrap();
        // The daemon could not load this file again.
        let both = format!("{older}log_persistence_max_entries = 250\n");
        assert!(toml::from_str::<Config>(&older).is_ok());
        assert!(toml::from_str::<Config>(&both).is_err());
        assert_eq!(
            save(&mut watcher, &authority, &both).await,
            Err("unsupported or mixed edit")
        );
        let running = authority.snapshot_config().observability;
        assert_eq!(running.log_persistence_max_entries, 300);
    }

    #[tokio::test]
    async fn disk_updates_keep_an_added_setting_pending_while_the_file_conflicts() {
        // Another writer moves the interval. The first file sampled after that
        // adds a setting which nobody else has touched.
        let added = format!("{CONFIG}\n[knowledge]\nmax_nodes = 620\n");
        let agreed = format!("{added}[heartbeat]\ninterval_minutes = 25\n");
        for first_save in [&added, &agreed] {
            let (_tmp, authority, mut watcher) = fixture();
            let mut newer = authority.snapshot_config();
            newer.heartbeat.interval_minutes = 25;
            let active = authority.publish_for_test(newer);
            let first = save(&mut watcher, &authority, first_save).await;
            if first_save == &added {
                assert_eq!(first, Err("concurrent edit"));
                assert_eq!(authority.published_revision(), active);
                assert_eq!(save(&mut watcher, &authority, &agreed).await, Ok(()));
            } else {
                assert_eq!(first, Ok(()));
            }
            let config = authority.snapshot_config();
            assert_eq!(config.knowledge.max_nodes, 620);
            assert_eq!(config.heartbeat.interval_minutes, 25);
            assert_eq!(
                authority.published_revision().sequence(),
                active.sequence() + 1
            );
        }
    }

    #[tokio::test]
    async fn disk_updates_accept_a_correction_after_another_setting_moves() {
        let (_tmp, authority, mut watcher) = fixture();
        let save = |watcher: &Observer, tasks: usize, concurrent: usize| {
            let text = CONFIG
                .replace("max_tasks = 64", &format!("max_tasks = {tasks}"))
                .replace(
                    "max_concurrent = 4",
                    &format!("max_concurrent = {concurrent}"),
                );
            std::fs::write(&watcher.path, text).unwrap();
            identity(&watcher.path, watcher.root).unwrap()
        };
        let limits = |authority: &LiveConfigAuthority| {
            let scheduler = authority.snapshot_config().scheduler;
            (scheduler.max_tasks, scheduler.max_concurrent)
        };
        let publish = |tasks: usize, concurrent: usize| {
            let mut newer = authority.snapshot_config();
            newer.scheduler.max_tasks = tasks;
            newer.scheduler.max_concurrent = concurrent;
            authority.publish_for_test(newer)
        };

        // Another writer raises concurrency and a stale save is refused.
        let raised = publish(64, 8);
        let saved = save(&watcher, 64, 4);
        assert_eq!(
            watcher.refresh(&authority, saved).await,
            Err("concurrent edit")
        );
        // Saving that writer's value settles it. Nothing changed, so nothing
        // is published.
        let saved = save(&watcher, 64, 8);
        assert_eq!(watcher.refresh(&authority, saved).await, Ok(()));
        assert_eq!(authority.published_revision(), raised);

        // The same conflict again, then the other writer moves the task limit
        // only. The next save corrects concurrency, which nobody else touched
        // since the refusal, so it counts.
        publish(64, 9);
        let saved = save(&watcher, 64, 8);
        assert_eq!(
            watcher.refresh(&authority, saved).await,
            Err("concurrent edit")
        );
        publish(16, 9);
        let saved = save(&watcher, 16, 6);
        assert_eq!(watcher.refresh(&authority, saved).await, Ok(()));
        assert_eq!(limits(&authority), (16, 6));
    }

    #[tokio::test]
    async fn disk_updates_refuse_an_older_copy_without_an_added_setting() {
        // The file leaves out one setting. Another writer changes it, which adds
        // it to the file, then an editor saves an older copy with its own edit.
        for (left_out, theirs, [from, to]) in [
            // Not set in the running configuration either.
            (
                "step_timeout_secs = 45\n",
                "step_timeout_secs = 90\n",
                ["max_tasks = 64", "max_tasks = 16"],
            ),
            (
                "max_tasks = 64\n",
                "max_tasks = 32\n",
                ["max_concurrent = 4", "max_concurrent = 8"],
            ),
            (
                "max_concurrent = 4\n",
                "max_concurrent = 8\n",
                ["max_tasks = 64", "max_tasks = 16"],
            ),
        ] {
            for sampled in [false, true] {
                let (_tmp, _, Observer { path, .. }) = fixture();
                let load = |text: &str| Config {
                    config_path: path.clone(),
                    ..toml::from_str(text).unwrap()
                };
                let opened = CONFIG.replace(left_out, "");
                std::fs::write(&path, &opened).unwrap();
                let authority = LiveConfigAuthority::for_tests(load(&opened));
                let mut watcher = Observer::arm(path.clone(), &authority).unwrap();

                let newer = CONFIG.replace(left_out, theirs);
                let active = authority.publish_for_test(load(&newer));
                // Once that save has been read, a copy without the setting
                // removes it, which needs a reload.
                let mut refused = "concurrent edit";
                if sampled {
                    assert_eq!(save(&mut watcher, &authority, &newer).await, Ok(()));
                    refused = "removed setting";
                }
                let older = opened.replace(from, to);
                for _ in 0..2 {
                    assert_eq!(
                        save(&mut watcher, &authority, &older).await,
                        Err(refused),
                        "{theirs}"
                    );
                }
                assert_eq!(authority.published_revision(), active);
                if sampled {
                    continue;
                }

                // The same file agrees once that writer puts the setting back.
                authority.publish_for_test(load(&opened));
                assert_eq!(save(&mut watcher, &authority, &older).await, Ok(()));
                assert_eq!(
                    running(&authority.snapshot_config()),
                    running(&load(&older))
                );
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn disk_updates_retry_a_file_that_could_not_be_read() {
        let (tmp, authority, watcher) = fixture();
        let mut config = authority.snapshot_config();
        config.loaded_from = Some(watcher.path.clone());
        let cancel = tokio_util::sync::CancellationToken::new();
        let task = start(authority.clone(), &config, cancel.clone())
            .await
            .unwrap();
        let timeout = || authority.snapshot_config().pacing.step_timeout_secs;

        // The file can still be examined but not opened, and restoring access
        // to its directory leaves the file's own stamp alone.
        private(tmp.path(), 0o300);
        // A different length, because an edit this soon after the fixture's
        // write can carry the same file times.
        let edit = CONFIG.replace("45", "120") + "[knowledge]\nmax_nodes = 620\n";
        std::fs::write(&watcher.path, edit).unwrap();
        let blocked = std::fs::File::open(tmp.path()).is_err();
        tokio::time::sleep(Duration::from_secs(10)).await;
        if blocked {
            assert_eq!(timeout(), Some(45));
        }
        private(tmp.path(), 0o700);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(timeout(), Some(120));
        assert_eq!(authority.snapshot_config().knowledge.max_nodes, 620);
        cancel.cancel();
        task.await.unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(start_paused = true)]
    async fn disk_updates_report_a_refused_file_once_and_leave_it_alone() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut events = zeroclaw_log::subscribe_or_install();
        let mut refusals = move || {
            std::iter::from_fn(|| events.try_recv().ok())
                .filter(|event| {
                    event["message"]
                        .as_str()
                        .is_some_and(|text| text.starts_with("Disk config change not applied"))
                })
                .map(|event| event["attributes"]["reason"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let (tmp, authority, watcher) = fixture();
        let mut config = authority.snapshot_config();
        config.loaded_from = Some(watcher.path.clone());
        let cancel = tokio_util::sync::CancellationToken::new();
        let task = start(authority.clone(), &config, cancel.clone())
            .await
            .unwrap();

        // Time is paused, so two saves can share a timestamp. Consecutive files
        // below differ in length and always get a stamp of their own.
        let lowest = |minutes| format!("{CONFIG}\n[heartbeat]\nmin_interval_minutes = {minutes}\n");
        let wait = || tokio::time::sleep(Duration::from_secs(10));
        std::fs::write(&watcher.path, lowest(121)).unwrap();
        wait().await;
        assert_eq!(refusals(), ["invalid heartbeat interval range"]);
        // Another writer's publication does not make it a new refusal.
        authority.publish_for_test(authority.snapshot_config());
        wait().await;
        assert_eq!(refusals(), [""; 0]);
        // Trying the same file again would now fail for another reason.
        private(tmp.path(), 0o300);
        let blocked = std::fs::File::open(tmp.path()).is_err();
        wait().await;
        assert_eq!(refusals(), [""; 0]);
        // A new file is tried until it can be read, and reported once.
        std::fs::write(&watcher.path, lowest(6)).unwrap();
        wait().await;
        if blocked {
            assert_eq!(refusals(), [UNREADABLE]);
        }
        private(tmp.path(), 0o700);
        wait().await;
        let lowest_running = || authority.snapshot_config().heartbeat.min_interval_minutes;
        assert_eq!(lowest_running(), 6);

        // Another writer moves a setting which none of these files name.
        let mut newer = authority.snapshot_config();
        newer.knowledge.max_nodes = 620;
        authority.publish_for_test(newer);
        for minutes in [12, 9] {
            std::fs::write(&watcher.path, lowest(minutes)).unwrap();
            wait().await;
            assert_eq!(refusals(), ["concurrent edit"]);
        }
        assert_eq!(lowest_running(), 6);
        let agreed = lowest(9) + "[knowledge]\nmax_nodes = 620\n";
        std::fs::write(&watcher.path, agreed).unwrap();
        wait().await;
        assert_eq!(refusals(), [""; 0]);
        assert_eq!(lowest_running(), 9);
        assert_eq!(authority.snapshot_config().knowledge.max_nodes, 620);
        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn disk_updates_arm_after_load_or_init_under_umask_0002() {
        const CHILD: &str = "ZEROCLAW_DISK_UPDATES_UMASK_CHILD";
        const TEST_NAME: &str =
            "daemon::disk_updates::tests::disk_updates_arm_after_load_or_init_under_umask_0002";
        if std::env::var_os(CHILD).is_none() {
            let tmp = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST_NAME])
                .env(CHILD, "1")
                .env("HOME", tmp.path())
                .env("ZEROCLAW_CONFIG_DIR", tmp.path().join("install"))
                .env_remove("ZEROCLAW_DATA_DIR")
                .env_remove("ZEROCLAW_WORKSPACE")
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{output:?}"
            );
            return;
        }

        // SAFETY: Only this test runs in the child with the process-wide umask.
        unsafe { libc::umask(0o002) };
        let config = Box::pin(Config::load_or_init()).await.unwrap();
        let authority = LiveConfigAuthority::for_tests(config.clone());
        let cancel = tokio_util::sync::CancellationToken::new();
        let task = start(authority, &config, cancel.clone()).await.unwrap();
        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn disk_updates_report_writable_paths_at_startup() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut events = zeroclaw_log::subscribe_or_install();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("my install");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, CONFIG).unwrap();
        let config = Config {
            config_path: path.clone(),
            loaded_from: Some(path.clone()),
            ..Config::default()
        };
        for (target, mode, kind, remedy) in [
            (&path, 0o660, "file", "chmod 600"),
            (&dir, 0o775, "directory", "chmod 700"),
        ] {
            private(&dir, 0o700);
            private(&path, 0o600);
            private(target, mode);
            let authority = LiveConfigAuthority::for_tests(config.clone());
            assert!(
                start(authority, &config, Default::default())
                    .await
                    .is_none()
            );
            let reason = format!("config {kind} is writable by its group or other users");
            let command = format!("{remedy} {}", crate::util::shell_escape(target.as_os_str()));
            let event = std::iter::from_fn(|| events.try_recv().ok())
                .find(|event| event["attributes"]["reason"] == reason)
                .unwrap_or_else(|| panic!("missing startup warning for {reason}"));
            let message = event["message"].as_str().unwrap();
            assert!(message.contains("Live edits to config.toml are off"));
            assert!(message.contains(&reason));
            assert!(message.contains(&command), "{message}");
            assert!(message.contains("reload or restart"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn disk_updates_log_a_refused_file_once() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut events = zeroclaw_log::subscribe_or_install();
        let (_tmp, authority, watcher) = fixture();
        let mut config = authority.snapshot_config();
        config.loaded_from = Some(watcher.path.clone());
        let cancel = tokio_util::sync::CancellationToken::new();
        let task = start(authority.clone(), &config, cancel.clone())
            .await
            .unwrap();

        // The second publication changes nothing about the file, as when a
        // writer's own save is seen just before that writer publishes it.
        let mut logged = 0;
        std::fs::write(&watcher.path, format!("{CONFIG}enabled = true\n")).unwrap();
        for _ in 0..2 {
            tokio::time::sleep(Duration::from_secs(10)).await;
            while let Ok(event) = events.try_recv() {
                logged += usize::from(event["attributes"]["reason"] == "unsupported or mixed edit");
            }
            authority.publish_for_test(authority.snapshot_config());
        }
        cancel.cancel();
        task.await.unwrap();
        assert_eq!(logged, 1);
    }

    #[test]
    fn disk_updates_refuse_unsafe_inputs() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let (tmp, _authority, watcher) = fixture();
        let path = &watcher.path;
        assert!(Sample::parse(&CONFIG.replace("version = 4", "version = 3")).is_err());
        let mut other_owner = watcher.root;
        other_owner.2 = other_owner.2.wrapping_add(1);
        assert_eq!(
            directory(&path.join("config.toml")),
            Err("config directory path is a symlink or not a directory")
        );
        assert_eq!(
            stamp(&std::fs::metadata(path).unwrap(), other_owner),
            Err("config file is not owned by the daemon user")
        );
        let mut other_directory = watcher.root;
        other_directory.1 = other_directory.1.wrapping_add(1);
        assert!(identity(path, other_directory).is_err());
        let shared_dir = tmp.path().join("untrusted");
        std::fs::create_dir(&shared_dir).unwrap();
        std::fs::set_permissions(&shared_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(directory(&shared_dir.join("config.toml")).is_err());
        let link = tmp.path().join("redirect");
        symlink(path, &link).unwrap();
        assert!(identity(&link, watcher.root).is_err());
        assert!(identity(&tmp.path().join("missing"), watcher.root).is_err());
        let alias = tmp.path().join("same");
        std::fs::hard_link(path, &alias).unwrap();
        assert!(identity(path, watcher.root).is_err());
        let unsafe_file = tmp.path().join("writable");
        std::fs::write(&unsafe_file, CONFIG).unwrap();
        std::fs::set_permissions(&unsafe_file, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(identity(&unsafe_file, watcher.root).is_err());
        let large = tmp.path().join("large");
        std::fs::File::create(&large)
            .unwrap()
            .set_len(MAX_BYTES + 1)
            .unwrap();
        private(&large, 0o600);
        assert_eq!(identity(&large, watcher.root), Err("oversized config file"));
    }
}
