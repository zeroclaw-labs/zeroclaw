//! Observe explicit edits to existing non-secret, numeric fields in a supervised
//! installation. The authority owns the only runtime configuration. Keep just
//! file identity, a digest of other settings and the three numeric values as
//! loaded at startup, as now in force and as last read.

use crate::LiveConfigAuthority;
use crate::live_config_authority::remedy_command;
use sha2::{Digest, Sha256};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use zeroclaw_config::live::ConfigRevision;
use zeroclaw_config::schema::Config;

const MAX_BYTES: u64 = 1024 * 1024;
const FIELDS: [(&str, &str); 3] = [
    ("pacing", "step_timeout_secs"),
    ("scheduler", "max_tasks"),
    ("scheduler", "max_concurrent"),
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

// Hash the canonical TOML with only the values (not their keys) masked.
// Adding/removing fields, editing a model or changing other configuration
// therefore needs deliberate operator review. No secret resolvers run here.
struct Sample {
    remainder: [u8; 32],
    values: [Option<u64>; FIELDS.len()],
}

impl Sample {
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
        let mut values = [None; FIELDS.len()];
        for (i, (section, field)) in FIELDS.iter().copied().enumerate() {
            if let Some(value) = table.get_mut(section).and_then(|s| s.get_mut(field)) {
                let number = value
                    .as_integer()
                    .and_then(|n| u64::try_from(n).ok())
                    .filter(|&n| n > 0 && n <= u64::from(u32::MAX))
                    .ok_or("invalid numeric setting")?;
                values[i] = Some(number);
                *value = toml::Value::Integer(0);
            }
        }
        let masked = toml::to_string(&table).map_err(|_| "unsupported TOML")?;
        Ok(Self {
            remainder: Sha256::digest(masked.as_bytes()).into(),
            values,
        })
    }

    /// A setting the file leaves out still means what the daemon `loaded`.
    fn matches_live(&self, current: &Config, loaded: &[Option<u64>; FIELDS.len()]) -> bool {
        let installed = installed(current);
        self.values.iter().enumerate().all(|(i, value)| {
            let (section, field) = FIELDS[i];
            value.or(loaded[i]) == installed[i]
                || current.prop_is_env_overridden(&format!("{section}.{field}"))
        })
    }
}

fn installed(config: &Config) -> [Option<u64>; FIELDS.len()] {
    [
        config.pacing.step_timeout_secs,
        Some(config.scheduler.max_tasks as u64),
        Some(config.scheduler.max_concurrent as u64),
    ]
}

struct Observer {
    path: PathBuf,
    root: Directory,
    seen: Stamp,
    revision: ConfigRevision,
    loaded: [Option<u64>; FIELDS.len()],
    /// The values in force at `revision`. A refused file moves `prior` but not
    /// these, so they alone show which settings another writer has changed.
    live: [Option<u64>; FIELDS.len()],
    prior: Sample,
}

impl Observer {
    fn arm(path: PathBuf, authority: &LiveConfigAuthority) -> Check<Self> {
        let root = directory(&path)?;
        let seen = identity(&path, root)?;
        let sample = Sample::load(&path, root, seen)?;
        let live = authority.live_handle();
        let current = live.read();
        let loaded = installed(&current);
        if !sample.matches_live(&current, &loaded) {
            return Err("file differs at startup");
        }
        Ok(Self {
            path,
            root,
            seen,
            revision: current.revision(),
            loaded,
            live: loaded,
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
        use futures_util::FutureExt;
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
        let (config, revision) = authority.live_handle().snapshot_with_revision();
        let live = installed(&config);
        let mut candidate = Box::new(config);
        let mut changed = false;
        for (i, (section, field)) in FIELDS.iter().enumerate() {
            if let Some(value) = sample.values[i]
                && self.prior.values[i] != Some(value)
            {
                let key = format!("{section}.{field}");
                if candidate.prop_is_env_overridden(&key) {
                    return Err("environment owns setting");
                }
                // Once another writer has moved a setting, an older file cannot
                // replace that value. Edits to the other settings still count.
                if live[i] == self.live[i] && live[i] != Some(value) {
                    candidate
                        .set_prop(&key, &value.to_string())
                        .map_err(|_| "invalid setting")?;
                    changed = true;
                }
            }
        }
        if changed {
            candidate.validate().map_err(|_| "validation failed")?;
        }
        // A failed check here also means "look again". Reported as a refusal,
        // it would be tied to a stamp that is unchanged once the cause clears.
        if self.stamp().await != Ok(expected) {
            return Err("unstable config");
        }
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
        // Publishing only the fields that changed would pair a rejected reading
        // with another writer's value, so the whole file has to agree.
        if !sample.matches_live(&candidate, &self.loaded) {
            // Quarantine the readings which lost to a concurrent writer, once. A
            // later deliberate edit may proceed without replaying them. An edit to
            // a setting no writer moved stays pending until the file agrees.
            if self.revision != revision {
                for (i, prior) in self.prior.values.iter_mut().enumerate() {
                    if live[i] != self.live[i] {
                        *prior = sample.values[i];
                    }
                }
                self.live = live;
                self.revision = revision;
                self.seen = expected;
            }
            return Err("concurrent edit");
        }
        let live = installed(&candidate);
        if changed {
            let next = commit
                .next_revision()
                .map_err(|_| "no available revision")?;
            commit
                .publish(next, *candidate)
                .map_err(|_| "config publication failed")?;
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
                let save = |watcher: &Observer, text: &str| {
                    std::fs::write(&watcher.path, text).unwrap();
                    identity(&watcher.path, watcher.root).unwrap()
                };
                let opened = CONFIG.replace(left_out, "");
                std::fs::write(&path, &opened).unwrap();
                let authority = LiveConfigAuthority::for_tests(load(&opened));
                let mut watcher = Observer::arm(path.clone(), &authority).unwrap();

                let newer = CONFIG.replace(left_out, theirs);
                let active = authority.publish_for_test(load(&newer));
                if sampled {
                    let saved = save(&watcher, &newer);
                    assert_eq!(
                        watcher.refresh(&authority, saved).await,
                        Err("unsupported or mixed edit")
                    );
                }
                let older = opened.replace(from, to);
                for _ in 0..2 {
                    let saved = save(&watcher, &older);
                    assert_eq!(
                        watcher.refresh(&authority, saved).await,
                        Err("concurrent edit"),
                        "{theirs}"
                    );
                }
                assert_eq!(authority.published_revision(), active);

                // The same file agrees once that writer puts the setting back.
                authority.publish_for_test(load(&opened));
                let saved = save(&watcher, &older);
                assert_eq!(watcher.refresh(&authority, saved).await, Ok(()));
                assert_eq!(
                    installed(&authority.snapshot_config()),
                    installed(&load(&older))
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
        std::fs::write(&watcher.path, CONFIG.replace("45", "120")).unwrap();
        let blocked = std::fs::File::open(tmp.path()).is_err();
        tokio::time::sleep(Duration::from_secs(10)).await;
        if blocked {
            assert_eq!(timeout(), Some(45));
        }
        private(tmp.path(), 0o700);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(timeout(), Some(120));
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
        std::fs::write(&watcher.path, format!("{CONFIG}max_run_history = 7\n")).unwrap();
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
