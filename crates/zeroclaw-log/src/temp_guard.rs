//! Staging area and ownership for temp files that are written and then renamed
//! over their destination.
//!
//! Any writer that stages a file next to its target and has fallible steps
//! before the final `rename` must own the temp file through this module, so an
//! early return removes it instead of leaking it, and so the orphan sweep can
//! tell a file that still has an owner from one that lost it.
//!
//! Two rules make that possible:
//!
//! * **Own namespace.** Temp files live in a staging directory of their own,
//!   `<log dir>/.zeroclaw-log-staging/`, under names derived from the full
//!   name of the log they belong to (using a digest for long names). Nothing
//!   else writes there, so the sweep never has to guess whether a name in the
//!   log directory is ours, and the entries the log readers list
//!   (`list_archives`) do not grow with leftovers.
//! * **Ownership by possession.** The producer holds an advisory lock
//!   (`File::try_lock`) on the temp file from its creation until the rename or
//!   the cleanup. The sweep removes only a file it can lock itself, so a lock
//!   that cannot be taken means a live owner, however old the file looks.
//!
//! The lock is advisory on Unix and mandatory on Windows, and cooperative on
//! both: it does not stop anything from deleting the file, it only tells a
//! sweep that follows the rule that somebody is using it.

use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

/// Name of the staging directory inside the log directory.
pub(crate) const STAGING_DIR_NAME: &str = ".zeroclaw-log-staging";

/// Which writer owns a temp file. Also the infix of its file name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TempKind {
    /// The rolling trim: `<file name>.tmp.<pid>.<nanos>`.
    Trim,
    /// The legacy-log migration: `<file name>.migrate.<pid>.<nanos>`.
    Migrate,
}

impl TempKind {
    /// Every writer kind. A reader of temp names matches against this list, so
    /// a new kind is recognized by adding it here and to [`TempKind::infix`].
    const ALL: [Self; 2] = [Self::Trim, Self::Migrate];

    fn infix(self, hashed: bool) -> &'static str {
        match (self, hashed) {
            (Self::Trim, false) => "tmp",
            (Self::Migrate, false) => "migrate",
            (Self::Trim, true) => "tmp-sha256",
            (Self::Migrate, true) => "migrate-sha256",
        }
    }
}

/// Directory that holds the active log.
pub(crate) fn log_dir_of(active: &Path) -> &Path {
    match active.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Staging directory for the log at `active`: `<log dir>/.zeroclaw-log-staging`.
pub(crate) fn staging_dir(active: &Path) -> PathBuf {
    log_dir_of(active).join(STAGING_DIR_NAME)
}

/// Leave room for the longest plain suffix, `.migrate.<u32>.<i64>` (40
/// bytes including separators and a possible sign), in a 255-byte file name.
/// A stable, fixed-size digest also avoids counting UTF-16 code units separately
/// when staging valid Unicode names on Windows.
const MAX_PLAIN_NAME_BYTES: usize = 215;

fn long_name_digest(name: &OsStr) -> Option<String> {
    let bytes = name.as_encoded_bytes();
    (bytes.len() > MAX_PLAIN_NAME_BYTES).then(|| format!("{:x}", Sha256::digest(bytes)))
}

/// Path of a staged temp file for `active` in its staging directory. Short
/// names retain `<file name>.<kind>.<pid>.<nanos>`. Long names instead use
/// `<sha256>.<kind>-sha256.<pid>.<nanos>`, hashing the whole basename, extension
/// included. The distinct kinds prevent a short basename that equals a digest
/// from sharing the digest's namespace. The exclusive create still protects
/// existing temps even if attempts have the same name, pid and timestamp.
pub(crate) fn staged_temp_path(active: &Path, kind: TempKind, now_nanos: i64) -> PathBuf {
    let file_name = active.file_name().unwrap_or_default();
    let digest = long_name_digest(file_name);
    let mut name = digest
        .as_deref()
        .map(OsString::from)
        .unwrap_or_else(|| OsString::from(file_name));
    name.push(format!(
        ".{}.{}.{}",
        kind.infix(digest.is_some()),
        std::process::id(),
        now_nanos
    ));
    staging_dir(active).join(name)
}

/// Recognizes the exact staging namespace of one log. Compute the digest once
/// per sweep rather than once per directory entry. Also recognize the original
/// plain shape for long names if a previous writer managed to create one.
pub(crate) struct StagedTempMatcher<'a> {
    active_file_name: &'a str,
    digest: Option<String>,
}

impl<'a> StagedTempMatcher<'a> {
    pub(crate) fn new(active_file_name: &'a str) -> Self {
        Self {
            active_file_name,
            digest: long_name_digest(OsStr::new(active_file_name)),
        }
    }

    pub(crate) fn parse(&self, file_name: &str) -> Option<i64> {
        parse_staged_name(self.active_file_name, file_name, false)
            .or_else(|| parse_staged_name(self.digest.as_deref()?, file_name, true))
    }
}

/// Return the creation time only for the exact namespace, known kind and two
/// ASCII-digit fields. No prefix matching, extra segments or overflowed values.
fn parse_staged_name(prefix: &str, file_name: &str, hashed: bool) -> Option<i64> {
    let rest = file_name.strip_prefix(prefix)?.strip_prefix('.')?;
    let mut parts = rest.split('.');
    let kind_part = parts.next()?;
    let pid_part = parts.next()?;
    let nanos_part = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    TempKind::ALL
        .into_iter()
        .find(|kind| kind.infix(hashed) == kind_part)?;
    ascii_digits(pid_part)?.parse::<u32>().ok()?;
    ascii_digits(nanos_part)?.parse().ok()
}

#[cfg(test)]
pub(crate) fn parse_staged_temp(active_file_name: &str, file_name: &str) -> Option<i64> {
    StagedTempMatcher::new(active_file_name).parse(file_name)
}

fn ascii_digits(part: &str) -> Option<&str> {
    (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())).then_some(part)
}

/// Make sure the staging directory of `active` exists and is a real directory.
///
/// An existing directory is accepted as it is: its mode and owner are not
/// checked, only that it is a real directory and not a link. Whoever can write
/// in the log directory can already replace the log, so this is declared as a
/// limit and not closed.
///
/// Fails closed: a link (or any non-directory) at that name is an error, so a
/// producer never stages through a link somebody planted, and the active log is
/// not touched. The name is looked at first and created only when absent, so the
/// common case costs one `symlink_metadata`. Created with mode `0o700` on Unix.
pub(crate) fn ensure_staging_dir(active: &Path) -> Result<PathBuf> {
    let dir = staging_dir(active);
    match real_directory_state(&dir)? {
        Some(true) => return Ok(dir),
        Some(false) => bail!(
            "staging path {} exists and is not a plain directory; refusing to use it",
            dir.display()
        ),
        None => {}
    }
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = DirBuilder::new();
        builder.mode(0o700);
        builder
    };
    #[cfg(not(unix))]
    let builder = DirBuilder::new();
    match builder.create(&dir) {
        Ok(()) => Ok(dir),
        // Another process created it first: judge what it left.
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            match real_directory_state(&dir)? {
                Some(true) => Ok(dir),
                _ => bail!(
                    "staging path {} exists and is not a plain directory; refusing to use it",
                    dir.display()
                ),
            }
        }
        Err(err) => {
            Err(err).with_context(|| format!("creating staging directory {}", dir.display()))
        }
    }
}

/// `Some(true)` for a real directory, `Some(false)` for anything else that is
/// there (a link included, since `symlink_metadata` does not follow it), `None`
/// when nothing is.
fn real_directory_state(dir: &Path) -> Result<Option<bool>> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => Ok(Some(meta.file_type().is_dir())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("inspecting {}", dir.display())),
    }
}

// Test seam: the last temp path created through `create_exclusive_temp` on this
// thread. Both writers create their temp file there, so a test can read the
// name each one really uses without a seam of its own.
#[cfg(test)]
thread_local! {
    static LAST_CREATED: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn record_created(path: &Path) {
    LAST_CREATED.with(|seen| *seen.borrow_mut() = Some(path.to_path_buf()));
}

#[cfg(test)]
pub(crate) fn last_created_temp() -> Option<PathBuf> {
    LAST_CREATED.with(|seen| seen.borrow().clone())
}

/// Take the ownership lock on `file` without waiting. The producers and the
/// sweep both go through here, so a test can make the lock fail the way a file
/// system without lock support does, which a real file cannot be made to do.
pub(crate) fn try_lock_file(file: &File) -> Result<(), TryLockError> {
    #[cfg(test)]
    {
        if LOCK_FAILURE.with(std::cell::Cell::get) {
            return Err(TryLockError::Error(io::Error::other(
                "injected: locking is not supported here",
            )));
        }
    }
    file.try_lock()
}

// Test seam: while armed on this thread, `try_lock_file` fails with an error
// that is not `WouldBlock`.
#[cfg(test)]
thread_local! {
    static LOCK_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Arms the lock failure for the current thread and disarms it on drop, so a
/// failing assertion cannot leak the armed state into a later test.
#[cfg(test)]
pub(crate) struct LockFailure;

#[cfg(test)]
impl LockFailure {
    pub(crate) fn arm() -> Self {
        LOCK_FAILURE.with(|flag| flag.set(true));
        Self
    }
}

#[cfg(test)]
impl Drop for LockFailure {
    fn drop(&mut self) {
        LOCK_FAILURE.with(|flag| flag.set(false));
    }
}

/// Removes the temp file on drop unless [`TempFileCleanup::disarm`] was called,
/// and holds the ownership lock on it until then.
///
/// Keep it alive until the rename, and let the file handle (or a writer that
/// owns it) go out of scope before the guard does, so only the guard's own
/// handle is left open when it removes the file.
pub(crate) struct TempFileCleanup {
    path: PathBuf,
    armed: bool,
    /// A clone of the temp file's handle that carries the lock. On Unix the
    /// lock belongs to the open file description, which the clone shares with
    /// the writer's handle, so it outlives that handle. `None` when the lock
    /// could not be taken (a file system without lock support): the file is
    /// then unowned for the sweep and only its age protects it.
    lock: Option<File>,
}

/// Create `path` exclusively (`create_new`, mode `0o600` on Unix), take the
/// ownership lock on it, and return the handle together with an armed guard.
/// Nothing fallible runs between the creation and the guard, so the file is
/// never left without an owner.
///
/// There is no atomic "create locked" in `std`: for the instant between the
/// creation and the lock the file has no lock, and only its age keeps a sweep
/// away from it.
///
/// `label` names the caller in the error context (`creating <label> temp ...`).
pub(crate) fn create_exclusive_temp(path: &Path, label: &str) -> Result<(File, TempFileCleanup)> {
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(path)
        .with_context(|| format!("creating {label} temp {}", path.display()))?;
    #[cfg(test)]
    record_created(path);
    let mut cleanup = TempFileCleanup::new(path.to_path_buf());
    cleanup.take_lock(&file);
    Ok((file, cleanup))
}

/// Set once this process has said that a temp file could not be locked.
static UNOWNED_REPORTED: AtomicBool = AtomicBool::new(false);

/// Say, once per process, that a temp file at `path` has no lock and so no owner
/// the sweep can see. `reported` is the once-flag, a parameter so a test can use
/// its own.
///
/// Once, and not at every trim: the warning is written into the log that is being
/// trimmed. Under `rolling` a trim runs after each append past the limit, so a
/// warning per trim would be one more entry per trim, and the next trim would
/// warn again. The first occurrence carries the cause, which does not change
/// for a given file system.
fn report_unowned(reported: &AtomicBool, path: &Path, cause: &dyn std::fmt::Display) {
    if reported.swap(true, Ordering::Relaxed) {
        return;
    }
    tracing::warn!(
        target: "zeroclaw_log",
        path = %path.display(),
        cause = %cause,
        "log: could not lock a temp file, so the orphan sweep cannot tell that it is in use and only its age protects it; further occurrences in this process are not reported"
    );
}

/// Stage a new temp file for the log at `active`: make sure the staging
/// directory is sound, name the file, create it and lock it.
pub(crate) fn create_staged_temp(
    active: &Path,
    kind: TempKind,
    label: &str,
) -> Result<(File, PathBuf, TempFileCleanup)> {
    ensure_staging_dir(active)?;
    let path = staged_temp_path(
        active,
        kind,
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
    );
    let (file, cleanup) = create_exclusive_temp(&path, label)?;
    Ok((file, path, cleanup))
}

impl TempFileCleanup {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            armed: true,
            lock: None,
        }
    }

    /// Take the lock on a clone of `file`. A failure does not stop the producer:
    /// the file stays unowned and only its age protects it from a sweep. It is
    /// said once per process (see [`report_unowned`]), so it is not silent.
    fn take_lock(&mut self, file: &File) {
        self.take_lock_reporting(file, &UNOWNED_REPORTED);
    }

    /// [`Self::take_lock`] with the once-flag as a parameter, so a test can use
    /// its own and not the process-wide one.
    fn take_lock_reporting(&mut self, file: &File, reported: &AtomicBool) {
        let holder = match file.try_clone() {
            Ok(holder) => holder,
            Err(err) => {
                report_unowned(reported, &self.path, &err);
                return;
            }
        };
        match try_lock_file(&holder) {
            Ok(()) => self.lock = Some(holder),
            // `TryLockError::Error` displays only "lock acquisition failed due to
            // I/O error": the cause the operator needs is the error inside it.
            Err(TryLockError::Error(err)) => report_unowned(reported, &self.path, &err),
            Err(err @ TryLockError::WouldBlock) => report_unowned(reported, &self.path, &err),
        }
    }

    /// Whether the guard holds the ownership lock.
    #[cfg(test)]
    pub(crate) fn holds_lock(&self) -> bool {
        self.lock.is_some()
    }

    /// Call right before the rename. On Windows the lock is mandatory: kept
    /// across the rename it would make the renamed log unreadable to every
    /// other handle, so it is released here. For the instant until the rename
    /// the file looks unowned, and only its age protects it: a sweep whose
    /// clock is ahead by more than the age threshold can remove it in that
    /// instant, which makes the rename fail and leaves the log unchanged (the
    /// next trim tries again). On Unix the lock is advisory, stays on the file
    /// through the rename and goes with the guard.
    pub(crate) fn before_rename(&mut self) {
        #[cfg(windows)]
        {
            self.lock = None;
        }
    }

    /// Call right after the rename succeeded: the file now is the destination.
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
        self.lock = None;
    }
}

impl Drop for TempFileCleanup {
    fn drop(&mut self) {
        // The file goes while the lock is still held, so the sweep never sees
        // a file that is being removed as one without an owner.
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::TryLockError;

    use super::*;

    const SHAPES: [&str; 4] = [
        "logs/runtime-trace.jsonl",
        "logs/trace",
        "logs/a.b.jsonl",
        "runtime-trace.jsonl",
    ];

    fn file_name(active: &Path) -> &str {
        active.file_name().unwrap().to_str().unwrap()
    }

    #[test]
    fn temp_cleanup_removes_only_uncommitted_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("migration.tmp");
        fs::write(&path, "pending").unwrap();
        {
            let _cleanup = TempFileCleanup::new(path.clone());
        }
        assert!(!path.exists(), "uncommitted temp file must be removed");

        fs::write(&path, "committed").unwrap();
        {
            let mut cleanup = TempFileCleanup::new(path.clone());
            cleanup.disarm();
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), "committed");
    }

    #[test]
    fn temp_creation_collision_preserves_existing_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("migration.tmp");
        fs::write(&path, "owned elsewhere").unwrap();

        assert!(create_exclusive_temp(&path, "migration").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "owned elsewhere");
    }

    #[test]
    fn staged_names_carry_the_whole_file_name_inside_the_staging_directory() {
        let pid = std::process::id();
        for active in SHAPES {
            let active = Path::new(active);
            let name = file_name(active);
            let dir = active.parent().unwrap();
            let dir = if dir.as_os_str().is_empty() {
                Path::new(".")
            } else {
                dir
            };
            for (kind, infix) in [(TempKind::Trim, "tmp"), (TempKind::Migrate, "migrate")] {
                assert_eq!(
                    staged_temp_path(active, kind, 42),
                    dir.join(STAGING_DIR_NAME)
                        .join(format!("{name}.{infix}.{pid}.42"))
                );
            }
        }
    }

    #[test]
    fn a_long_basename_uses_a_bounded_strict_namespace() {
        let short = "x".repeat(MAX_PLAIN_NAME_BYTES);
        let long = format!("{short}x");
        let plain = staged_temp_path(Path::new(&short), TempKind::Migrate, i64::MAX);
        let hashed = staged_temp_path(Path::new(&long), TempKind::Migrate, i64::MAX);
        let hashed_name = file_name(&hashed);
        assert!(file_name(&plain).starts_with(&format!("{short}.migrate.")));
        assert!(file_name(&plain).len() <= 255);
        assert!(hashed_name.len() <= 255);
        assert_eq!(parse_staged_temp(&long, hashed_name), Some(i64::MAX));
        assert_eq!(parse_staged_temp(&short, hashed_name), None);
        assert_eq!(parse_staged_temp(&long, &format!("{hashed_name}.1")), None);
        // Earlier writers could still create this plain shape for some long
        // basenames. Keep recognizing it, but never one for another log.
        assert_eq!(
            parse_staged_temp(&long, &format!("{long}.tmp.1.2")),
            Some(2)
        );
        assert_eq!(parse_staged_temp(&short, &format!("{long}.tmp.1.2")), None);
    }

    #[cfg(unix)]
    #[test]
    fn long_non_utf8_filenames_can_create_distinct_staged_files() {
        use std::os::unix::ffi::OsStringExt;

        let tmp = tempfile::tempdir().unwrap();
        let mut bytes = vec![b'x'; 230];
        bytes.push(0xff);
        let path = tmp.path().join(OsString::from_vec(bytes.clone()));
        bytes.pop();
        bytes.push(0xfe);
        let other = tmp.path().join(OsString::from_vec(bytes));
        // Linux supports non-UTF-8 basenames; other Unix file systems may
        // reject them. The staging helper itself must preserve byte identity.
        #[cfg(target_os = "linux")]
        {
            fs::write(&path, "log\n").unwrap();
            fs::write(&other, "other\n").unwrap();
        }
        let first = staged_temp_path(&path, TempKind::Trim, 5);
        let second = staged_temp_path(&other, TempKind::Trim, 5);
        assert_ne!(first, second);
        let (file, staged, cleanup) = create_staged_temp(&path, TempKind::Trim, "trim").unwrap();
        drop(file);
        assert!(staged.exists());
        drop(cleanup);
        assert!(!staged.exists());
    }

    #[test]
    fn a_staged_temp_name_is_recognized_and_gives_back_its_time() {
        for active in SHAPES {
            let active = Path::new(active);
            let log_name = file_name(active);
            for kind in [TempKind::Trim, TempKind::Migrate] {
                let produced = staged_temp_path(active, kind, 1_234_567);
                let name = file_name(&produced);
                assert_eq!(
                    parse_staged_temp(log_name, name),
                    Some(1_234_567),
                    "{name} must round-trip for the active path {}",
                    active.display()
                );
            }
        }
    }

    #[test]
    fn a_name_of_another_log_or_shape_is_not_recognized() {
        let log = "trace.jsonl";
        assert_eq!(parse_staged_temp(log, "other.jsonl.tmp.1.2"), None);
        assert_eq!(parse_staged_temp(log, "trace.jsonl.tmp.1.2.3"), None);
        assert_eq!(parse_staged_temp(log, "trace.jsonl.tmp.+1.2"), None);
        assert_eq!(parse_staged_temp(log, "trace.jsonl.tmp.1"), None);
        assert_eq!(parse_staged_temp(log, "trace.jsonl.tmp.1.2"), Some(2));
        assert_eq!(parse_staged_temp(log, "trace.jsonl.migrate.7.8"), Some(8));
        assert_eq!(
            parse_staged_temp(log, "trace.jsonl.tmp.4294967296.2"),
            None,
            "a process id that does not fit u32 is not ours"
        );
        // The format the sweep used to delete: `<stem>.tmp.<pid>.<nanos>`. It
        // must not parse as a staged name of the same log.
        assert_eq!(parse_staged_temp(log, "trace.tmp.1.2"), None);
    }

    #[test]
    fn two_logs_of_one_directory_do_not_share_a_namespace() {
        // `x.jsonl` and `x.log` have the same stem. The whole file name is the
        // prefix, so a temp name of one is not a temp name of the other.
        let one = staged_temp_path(Path::new("logs/x.jsonl"), TempKind::Trim, 5);
        let other = staged_temp_path(Path::new("logs/x.log"), TempKind::Trim, 5);
        assert_eq!(parse_staged_temp("x.jsonl", file_name(&one)), Some(5));
        assert_eq!(parse_staged_temp("x.log", file_name(&one)), None);
        assert_eq!(parse_staged_temp("x.log", file_name(&other)), Some(5));
        assert_eq!(parse_staged_temp("x.jsonl", file_name(&other)), None);
    }

    #[test]
    fn the_staging_directory_is_created_once_and_reused() {
        let tmp = tempfile::tempdir().unwrap();
        let active = tmp.path().join("trace.jsonl");

        let first = ensure_staging_dir(&active).unwrap();
        fs::write(first.join("keep"), "x").unwrap();
        let second = ensure_staging_dir(&active).unwrap();

        assert_eq!(first, second);
        assert_eq!(first, tmp.path().join(STAGING_DIR_NAME));
        assert!(
            second.join("keep").exists(),
            "a second call keeps its content"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_staging_directory_is_private_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = ensure_staging_dir(&tmp.path().join("trace.jsonl")).unwrap();
        let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn a_staging_path_that_is_a_link_is_refused_and_nothing_is_written_through_it() {
        let tmp = tempfile::tempdir().unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, tmp.path().join(STAGING_DIR_NAME)).unwrap();
        let active = tmp.path().join("trace.jsonl");
        fs::write(&active, "log\n").unwrap();

        let refused = create_staged_temp(&active, TempKind::Trim, "trim");

        assert!(refused.is_err(), "a linked staging directory fails closed");
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
        assert_eq!(fs::read_to_string(&active).unwrap(), "log\n");
    }

    #[test]
    fn a_staging_path_that_is_a_regular_file_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join(STAGING_DIR_NAME), "not a directory").unwrap();

        assert!(ensure_staging_dir(&tmp.path().join("trace.jsonl")).is_err());
    }

    #[test]
    fn a_staged_temp_is_locked_while_its_guard_lives_and_free_after() {
        let tmp = tempfile::tempdir().unwrap();
        let active = tmp.path().join("trace.jsonl");
        let (file, path, mut cleanup) =
            create_staged_temp(&active, TempKind::Trim, "trim").unwrap();
        assert!(cleanup.holds_lock(), "the temp file must be created locked");
        drop(file); // the writer's own handle goes first, as in the producers

        let probe = File::open(&path).unwrap();
        assert!(
            matches!(probe.try_lock(), Err(TryLockError::WouldBlock)),
            "a second handle must see an owner while the guard lives"
        );

        cleanup.disarm();
        assert!(
            probe.try_lock().is_ok(),
            "once the guard lets go, nobody owns the file"
        );
    }

    #[test]
    fn a_file_system_without_locks_does_not_stop_the_producer() {
        // On such a file system the temp file has no owner the sweep can see,
        // and only its age protects it. The trim or migration itself must go
        // on: failing it would stop the log from being trimmed at all.
        let tmp = tempfile::tempdir().unwrap();
        let active = tmp.path().join("trace.jsonl");
        let _no_locks = LockFailure::arm();

        let (mut file, path, mut cleanup) =
            create_staged_temp(&active, TempKind::Trim, "trim").unwrap();

        assert!(!cleanup.holds_lock(), "no lock could be taken");
        io::Write::write_all(&mut file, b"data\n").unwrap();
        drop(file);
        cleanup.before_rename();
        cleanup.disarm();
        assert_eq!(fs::read_to_string(&path).unwrap(), "data\n");
    }

    #[test]
    fn a_temp_file_that_cannot_be_locked_is_reported_once() {
        use crate::test_support::CapturedWarnings;

        let reported = AtomicBool::new(false);
        let warnings = CapturedWarnings::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(warnings.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish();
        let cause = io::Error::other("locking is not supported here");

        tracing::subscriber::with_default(subscriber, || {
            report_unowned(&reported, Path::new("staging/trace.jsonl.tmp.1.2"), &cause);
            report_unowned(&reported, Path::new("staging/trace.jsonl.tmp.1.3"), &cause);
        });

        let text = warnings.text();
        assert_eq!(
            text.matches("could not lock a temp file").count(),
            1,
            "{text}"
        );
        assert!(
            text.contains("trace.jsonl.tmp.1.2"),
            "the first file: {text}"
        );
        assert!(
            text.contains("locking is not supported here"),
            "the cause: {text}"
        );
    }

    #[test]
    fn a_producer_that_cannot_lock_its_temp_file_says_so() {
        use crate::test_support::CapturedWarnings;

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("trace.jsonl.tmp.1.2");
        let file = File::create(&path).unwrap();
        let warnings = CapturedWarnings::default();
        let subscriber = || {
            tracing_subscriber::fmt()
                .with_writer(warnings.clone())
                .with_ansi(false)
                .with_max_level(tracing::Level::WARN)
                .finish()
        };

        // Control: a lock that can be taken says nothing.
        let reported = AtomicBool::new(false);
        let mut cleanup = TempFileCleanup::new(path.clone());
        tracing::subscriber::with_default(subscriber(), || {
            cleanup.take_lock_reporting(&file, &reported);
        });
        assert!(cleanup.holds_lock(), "the lock could be taken");
        assert!(!reported.load(Ordering::Relaxed));
        assert_eq!(warnings.text(), "");
        cleanup.disarm();

        // A lock that fails with an error is reported, with its cause.
        let reported = AtomicBool::new(false);
        let mut cleanup = TempFileCleanup::new(path.clone());
        let _no_locks = LockFailure::arm();
        tracing::subscriber::with_default(subscriber(), || {
            cleanup.take_lock_reporting(&file, &reported);
        });
        assert!(!cleanup.holds_lock(), "no lock could be taken");
        assert!(reported.load(Ordering::Relaxed));
        let text = warnings.text();
        assert_eq!(
            text.matches("could not lock a temp file").count(),
            1,
            "{text}"
        );
        assert!(
            text.contains("injected: locking is not supported here"),
            "the cause: {text}"
        );
        cleanup.disarm();
    }

    #[test]
    fn a_locked_temp_file_can_be_renamed_over_its_destination() {
        // The producers rename while the guard is alive. On Windows the guard
        // releases the (mandatory) lock first; on Unix it keeps the advisory one.
        let tmp = tempfile::tempdir().unwrap();
        let active = tmp.path().join("trace.jsonl");
        fs::write(&active, "old\n").unwrap();
        let (mut file, path, mut cleanup) =
            create_staged_temp(&active, TempKind::Trim, "trim").unwrap();
        io::Write::write_all(&mut file, b"new\n").unwrap();
        drop(file);

        cleanup.before_rename();
        fs::rename(&path, &active).unwrap();
        cleanup.disarm();

        assert_eq!(fs::read_to_string(&active).unwrap(), "new\n");
        assert!(!path.exists());
    }

    #[cfg(windows)]
    #[test]
    fn on_windows_the_lock_is_released_before_the_rename() {
        let tmp = tempfile::tempdir().unwrap();
        let active = tmp.path().join("trace.jsonl");
        let (file, _path, mut cleanup) =
            create_staged_temp(&active, TempKind::Trim, "trim").unwrap();
        drop(file);

        cleanup.before_rename();

        assert!(!cleanup.holds_lock());
    }

    #[cfg(unix)]
    #[test]
    fn on_unix_the_advisory_lock_stays_through_the_rename() {
        let tmp = tempfile::tempdir().unwrap();
        let active = tmp.path().join("trace.jsonl");
        let (file, _path, mut cleanup) =
            create_staged_temp(&active, TempKind::Trim, "trim").unwrap();
        drop(file);

        cleanup.before_rename();

        assert!(cleanup.holds_lock());
    }

    #[test]
    fn a_guard_that_removes_its_file_does_so_while_still_owning_it() {
        let tmp = tempfile::tempdir().unwrap();
        let active = tmp.path().join("trace.jsonl");
        let (file, path, cleanup) = create_staged_temp(&active, TempKind::Trim, "trim").unwrap();
        drop(file);

        drop(cleanup);

        assert!(!path.exists(), "an armed guard removes its temp file");
    }
}
