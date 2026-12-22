//! Background sweep of orphaned temp files in the log's staging directory.
//!
//! The rolling trim and the legacy-log migration each stage a temp file in
//! `<log dir>/.zeroclaw-log-staging/` and rename it over the log. A scope guard
//! removes that file on an error, but `Drop` does not run when the process is
//! killed, loses power, or panics in a build that aborts on panic, so those
//! files are left behind. This sweep removes them once the writer starts.
//!
//! It deletes files, so it is deliberately narrow:
//!
//! * **Only the staging directory.** It never lists the log directory, so a
//!   file there is out of reach whatever its name, including the
//!   `<stem>.tmp.<pid>.<nanos>` and `<stem>.migrate.<pid>.<nanos>` files that
//!   earlier versions left next to the log: nothing proves they are ours.
//! * **Only the names of this log**, using its full basename or a digest of
//!   that basename, and only regular files (never links or directories).
//! * **Only what has no owner.** A producer holds a lock on its temp file until
//!   it renames or removes it. The sweep takes the same lock and deletes only a
//!   file it obtains it on, holding it while it removes. A lock it cannot take
//!   means a live owner, however old the file looks, and any other error keeps
//!   the file.
//! * **Only what is old.** The age in the name and the time since the last
//!   modification must both reach [`ORPHAN_MIN_AGE`]. With the lock this no
//!   longer proves anything about ownership: it covers the instant between a
//!   producer creating its file and locking it, and the instant on Windows
//!   between it releasing the lock and renaming.
//! * **Through a directory handle.** The staging directory is opened once,
//!   without following a link, and every later operation goes through that
//!   handle. On Unix the operations are relative to it, so a log directory that
//!   is moved or replaced during the sweep redirects nothing. On Windows
//!   `cap-std` removes by a path rebuilt from the handle, so what the sweep
//!   relies on is that the handle is opened without delete access, which keeps
//!   the directory from being renamed or replaced while the sweep holds it. Before
//!   removing, the file that was opened and locked is compared with what the
//!   name points at now, and anything else is kept.
//!
//! What it does not cover, declared rather than closed:
//!
//! * **Leftovers from earlier versions.** `runtime-trace.tmp.<pid>.<nanos>`
//!   files that sit next to the log are never listed, so they are never removed
//!   by this sweep. They are removed by hand (see the operator docs).
//! * **Writers with write access to the staging directory.** Such a process can
//!   already replace the log itself. Among other things it can put a FIFO in
//!   place of a temp file after the sweep looked at it; the sweep's open would
//!   then wait for a writer, which stalls that sweep and, since one runs at a
//!   time, every later one in this process (read from the code, not
//!   reproduced). It can also leave the directory with a mode or
//!   owner the producer does not check: an existing staging directory is only
//!   required to be a real directory.
//! * **File systems whose locks do not behave as `flock`/`LockFileEx`**, such as
//!   NFS or SMB. Not tested. The sweep opens a file read-only to lock it, which
//!   the standard library documents as unspecified for some systems. A lock
//!   error keeps the file and is counted in `errors`; whether a lock there can
//!   wrongly look free to the sweep of the same process is not verified.

use std::fs::TryLockError;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use cap_fs_ext::DirExt;
use cap_std::ambient_authority;
use cap_std::fs::{Dir, Metadata};

use crate::temp_guard::{
    STAGING_DIR_NAME, StagedTempMatcher, log_dir_of, staging_dir, try_lock_file,
};

/// A temp file younger than this may belong to a producer that has not locked
/// it yet, so it is kept. Two readings must both reach it: the creation time in
/// the file name (known from the name alone, once the entry is known to be a
/// regular file), and the time of the file's last modification (read only for
/// entries whose name already looks old). Writing to the file delays its
/// removal; a file whose modification time was set back by hand (`touch -d`,
/// `cp -p`) is judged by that time.
///
/// This is a guard for the instants described in the module comment, not the
/// proof of ownership: a producer that runs for hours, or is stopped for
/// hours, still holds its lock and keeps its file. Neither reading helps when
/// the sweeping clock is ahead of the clock that stamped the file, but then the
/// lock still protects a live owner.
///
/// Not a config key: nothing here needs an operator to tune it.
pub(crate) const ORPHAN_MIN_AGE: Duration = Duration::from_secs(30 * 60);

/// Removals between pauses, and how long each pause lasts. Keeps a directory
/// with a very large backlog from monopolizing the disk while the daemon starts.
pub(crate) struct Throttle {
    /// Pause after every `every` removals; `0` never pauses.
    pub(crate) every: usize,
    pub(crate) pause: Duration,
}

/// Pause 1 ms after every 256 removals. Measured once, on one machine (a virtual
/// disk, 100000 empty files), on an earlier version of the sweep that did not
/// open or lock each file: it took about 1.5 s, and the tail latency of a
/// concurrent synced write stayed well below what it reaches without the
/// pauses. The version here opens, reads the metadata of and locks every orphan
/// whose name is old, which that measurement did not include, and it has not
/// been measured again. Other disks may want other values.
const SWEEP_THROTTLE: Throttle = Throttle {
    every: 256,
    pause: Duration::from_millis(1),
};

/// What one pass over the directory found and did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SweepReport {
    /// Orphans removed.
    pub(crate) deleted: usize,
    /// Orphan-shaped files younger than the threshold, by the time in their
    /// name or by their last modification.
    pub(crate) kept_recent: usize,
    /// Orphan-shaped files whose age cannot be trusted: stamped later than now
    /// (the clock went backwards, or the name is not ours), stamped `0` (the
    /// writer's own clock was out of range), or modified at a time that is in
    /// the future or not representable. Kept, because deleting on a doubtful
    /// age is the destructive choice.
    pub(crate) kept_future: usize,
    /// Orphan-shaped entries that are not regular files: links, directories and
    /// anything else that is not a regular file (FIFOs, sockets, devices).
    pub(crate) kept_not_regular: usize,
    /// Old orphan-shaped files whose lock is held: a live owner.
    pub(crate) kept_owned: usize,
    /// Files that were not what the name pointed at once they were locked: the
    /// name was replaced between opening and removing.
    pub(crate) kept_changed: usize,
    /// Orphans that were gone by the time the sweep removed them.
    pub(crate) already_gone: usize,
    /// Entries that could not be listed, inspected, locked or removed.
    pub(crate) errors: usize,
    /// The first of those errors, for the log.
    pub(crate) first_error: Option<String>,
    /// Age by name of the oldest and of the newest orphan-shaped regular file
    /// whose name stamp is usable (not `0`, not in the future).
    pub(crate) oldest_age: Option<Duration>,
    pub(crate) newest_age: Option<Duration>,
}

impl SweepReport {
    fn note_error(&mut self, path: &Path, err: &io::Error) {
        self.errors += 1;
        self.first_error
            .get_or_insert_with(|| format!("{}: {err}", path.display()));
    }
}

/// What the file system says a file is, to tell the one that was opened from
/// what its name points at later. Device and inode on Unix. `cap-std` does not
/// expose a file index on Windows, so there it is the length and the creation
/// time: a weaker check. Equal values count as "the same file", so a weaker
/// check errs towards removing, not keeping: a file that was renamed away and
/// replaced by another of the same length and creation time (NTFS may carry a
/// creation time over to a file created under the same name soon after) would
/// be taken for the one that was locked. Doing that needs write access to the
/// staging directory.
#[cfg(unix)]
type FileIdentity = (u64, u64);
#[cfg(not(unix))]
type FileIdentity = (u64, Option<SystemTime>);

#[cfg(unix)]
fn identity(meta: &Metadata) -> FileIdentity {
    use cap_std::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
fn identity(meta: &Metadata) -> FileIdentity {
    (meta.len(), meta.created().ok().map(|time| time.into_std()))
}

/// One pass over the staging directory of `active`, removing orphaned temp
/// files at least `threshold` old as of `now_nanos` (nanoseconds since the Unix
/// epoch).
///
/// A log or staging directory that does not exist has nothing to sweep and is
/// not an error. It fails when the log directory or the staging directory
/// exists but cannot be opened (a staging directory that is a link is refused)
/// or listed; a problem with one entry is counted in the report and the pass
/// continues.
pub(crate) fn sweep_orphans(
    active: &Path,
    now_nanos: i64,
    threshold: Duration,
    throttle: &Throttle,
) -> Result<SweepReport> {
    sweep_with_pause(active, now_nanos, threshold, throttle, thread::sleep)
}

/// [`sweep_orphans`] with the pause injected, so a test can count pauses
/// instead of sleeping.
fn sweep_with_pause(
    active: &Path,
    now_nanos: i64,
    threshold: Duration,
    throttle: &Throttle,
    mut pause: impl FnMut(Duration),
) -> Result<SweepReport> {
    let dir = log_dir_of(active);
    let log_name = active
        .file_name()
        .and_then(|name| name.to_str())
        .with_context(|| format!("log path {} has no UTF-8 file name", active.display()))?;
    let matcher = StagedTempMatcher::new(log_name);
    let staging_path = staging_dir(active);
    let top = match Dir::open_ambient_dir(dir, ambient_authority()) {
        Ok(top) => top,
        // The writer creates the log directory on its first write, so on a
        // fresh install it does not exist yet when the sweep starts. No
        // directory means no leftovers, and it must not be reported: a warning
        // here is itself written into the log being started.
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(SweepReport::default()),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("opening {} for orphaned temp files", dir.display()));
        }
    };
    // Without following a link: a staging directory that is a link is refused,
    // never swept through.
    let staging = match top.open_dir_nofollow(STAGING_DIR_NAME) {
        Ok(staging) => staging,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(SweepReport::default()),
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "opening {} (a link or a file there is refused)",
                    staging_path.display()
                )
            });
        }
    };
    let entries = staging
        .read_dir(".")
        .with_context(|| format!("listing {} for orphaned temp files", staging_path.display()))?;

    let mut report = SweepReport::default();
    let mut removals: usize = 0;
    // Lazy: a directory with millions of leftovers is never held in memory.
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                report.note_error(&staging_path, &err);
                continue;
            }
        };
        // The cheap name check comes first: a directory with millions of
        // unrelated entries costs no system call per entry.
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(stamp_nanos) = matcher.parse(name) else {
            continue;
        };
        // `DirEntry::file_type` does not follow links, so a link or directory
        // with an orphan's name is left alone.
        match entry.file_type() {
            Ok(kind) if kind.is_file() => {}
            Ok(_) => {
                report.kept_not_regular += 1;
                continue;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                report.already_gone += 1;
                continue;
            }
            Err(err) => {
                report.note_error(&staging_path.join(name), &err);
                continue;
            }
        }

        // `0` is what a writer records when its own clock was out of range, so
        // the real creation time is unknown; against a normal clock it would
        // look decades old and a live temp file would be removed.
        if stamp_nanos == 0 {
            report.kept_future += 1;
            continue;
        }
        let Some(age) = elapsed_since(now_nanos, stamp_nanos) else {
            report.kept_future += 1;
            continue;
        };
        report.oldest_age = Some(report.oldest_age.map_or(age, |oldest| oldest.max(age)));
        report.newest_age = Some(report.newest_age.map_or(age, |newest| newest.min(age)));
        if age < threshold {
            report.kept_recent += 1;
            continue;
        }

        match judge_and_remove(
            &staging,
            #[cfg(test)]
            &staging_path,
            name,
            now_nanos,
            threshold,
        ) {
            Outcome::Deleted => {
                report.deleted += 1;
                removals += 1;
                if throttle.every > 0
                    && removals.is_multiple_of(throttle.every)
                    && !throttle.pause.is_zero()
                {
                    pause(throttle.pause);
                }
            }
            Outcome::KeptRecent => report.kept_recent += 1,
            Outcome::KeptFuture => report.kept_future += 1,
            Outcome::KeptNotRegular => report.kept_not_regular += 1,
            Outcome::KeptOwned => report.kept_owned += 1,
            Outcome::KeptChanged => report.kept_changed += 1,
            Outcome::Gone => report.already_gone += 1,
            Outcome::Failed(err) => report.note_error(&staging_path.join(name), &err),
        }
    }
    Ok(report)
}

/// What became of one candidate.
enum Outcome {
    Deleted,
    KeptRecent,
    KeptFuture,
    KeptNotRegular,
    KeptOwned,
    KeptChanged,
    Gone,
    Failed(io::Error),
}

/// Decide whether `name` in `staging` is an orphan and remove it if so. The
/// name has already passed the name checks and its age by name.
fn judge_and_remove(
    staging: &Dir,
    // Only the test seam needs it: the path of `staging` as the test sees it.
    #[cfg(test)] staging_path: &Path,
    name: &str,
    now_nanos: i64,
    threshold: Duration,
) -> Outcome {
    // The file is opened (not looked at by name again) and everything below is
    // read from the handle. `symlink_metadata` would not follow a link that
    // replaced it, but the handle is the thing that gets locked, so it is also
    // the thing that is judged. On Windows `DirEntry::metadata` would return
    // what the directory entry holds, and NTFS refreshes that entry lazily
    // while a handle is open: a file written for minutes without a sync can
    // still report the time it was created.
    let file = match staging.open(name) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Outcome::Gone,
        Err(err) => return Outcome::Failed(err),
    };
    let opened = match file.metadata() {
        Ok(meta) => meta,
        Err(err) => return Outcome::Failed(err),
    };
    if !opened.is_file() {
        return Outcome::KeptNotRegular;
    }
    // The file's own last modification is the second witness of its age, read
    // only here so a directory of unrelated entries, and every young orphan,
    // cost no extra call. Unreadable means unknown, and unknown is kept.
    let Some(idle) = opened
        .modified()
        .ok()
        .and_then(|time| nanos_since_epoch(time.into_std()))
        .and_then(|modified_nanos| elapsed_since(now_nanos, modified_nanos))
    else {
        return Outcome::KeptFuture;
    };
    if idle < threshold {
        return Outcome::KeptRecent;
    }

    // Ownership: only a file this sweep can lock has no owner. The lock is kept
    // until the file is gone, so no producer can take it over meanwhile.
    let file = file.into_std();
    match try_lock_file(&file) {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Outcome::KeptOwned,
        Err(TryLockError::Error(err)) => return Outcome::Failed(err),
    }

    #[cfg(test)]
    before_remove_hook(&staging_path.join(name));

    // The lock is on the file that was opened. Remove only if the name still
    // points at that same file. The window between this comparison and the
    // removal is not closed: there is no unlink by inode.
    match staging.symlink_metadata(name) {
        Ok(named) if identity(&named) == identity(&opened) => {}
        Ok(_) => return Outcome::KeptChanged,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Outcome::Gone,
        Err(err) => return Outcome::Failed(err),
    }
    match staging.remove_file(name) {
        Ok(()) => Outcome::Deleted,
        Err(err) if err.kind() == io::ErrorKind::NotFound => Outcome::Gone,
        Err(err) => Outcome::Failed(err),
    }
}

/// Time from `then_nanos` to `now_nanos`, or `None` when `then_nanos` is later
/// than now (the two clocks disagree, so the age is not known).
fn elapsed_since(now_nanos: i64, then_nanos: i64) -> Option<Duration> {
    let nanos = u64::try_from(now_nanos.saturating_sub(then_nanos)).ok()?;
    Some(Duration::from_nanos(nanos))
}

/// `time` as nanoseconds since the Unix epoch, or `None` when it is before the
/// epoch or does not fit.
fn nanos_since_epoch(time: SystemTime) -> Option<i64> {
    let since = time.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(since.as_nanos()).ok()
}

// Test seam: runs for each candidate right after its lock is taken and before
// its removal, letting a test change the entry inside the window between
// "judged an orphan" and "removed".
#[cfg(test)]
type BeforeRemoveHook = Box<dyn FnMut(&Path)>;

#[cfg(test)]
thread_local! {
    static BEFORE_REMOVE: std::cell::RefCell<Option<BeforeRemoveHook>> =
        const { std::cell::RefCell::new(None) };
}

/// Run the installed seam, if any. The callback is moved out for the call so it
/// can itself touch the directory without re-entering a live borrow.
#[cfg(test)]
fn before_remove_hook(path: &Path) {
    let mut hook = BEFORE_REMOVE.with(|slot| slot.borrow_mut().take());
    if let Some(callback) = hook.as_mut() {
        callback(path);
    }
    BEFORE_REMOVE.with(|slot| *slot.borrow_mut() = hook);
}

/// At most one sweep runs at a time. A config reload while one is running does
/// not start another. This only avoids duplicate work: correctness rests on the
/// locks, not on it.
static SWEEP_RUNNING: AtomicBool = AtomicBool::new(false);

/// Proof that this caller owns the running-sweep flag; releases it on drop.
pub(crate) struct SweepSlot(());

impl Drop for SweepSlot {
    fn drop(&mut self) {
        SWEEP_RUNNING.store(false, Ordering::Release);
    }
}

pub(crate) fn try_begin_sweep() -> Option<SweepSlot> {
    SWEEP_RUNNING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .ok()
        .map(|_| SweepSlot(()))
}

/// Start a background sweep of the staging directory of `active`, unless one is
/// running.
///
/// Never blocks the caller: the writer starts while the daemon holds ownership
/// of its configuration, and a directory with millions of leftovers would stall
/// that start. The thread is detached; if the process exits the sweep stops
/// between two independent removals. Under test the sweep runs inline, so tests
/// do not depend on thread timing.
pub(crate) fn spawn_orphan_sweep(active: &Path) {
    let Some(slot) = try_begin_sweep() else {
        tracing::debug!(
            target: "zeroclaw_log",
            path = %active.display(),
            "log: an orphan temp-file sweep is already running; not starting another"
        );
        return;
    };
    #[cfg(test)]
    run_sweep(active, slot);
    #[cfg(not(test))]
    start_or_warn(active, slot, start_sweep_thread);
}

/// Hands the sweep to `start`. If the thread cannot be started the writer goes
/// on without the sweep: it is housekeeping, not durability. `start` takes the
/// slot, so a start that fails has already let go of it and the next request
/// can run. The starter is a parameter so a test can make it fail.
fn start_or_warn(
    active: &Path,
    slot: SweepSlot,
    start: impl FnOnce(PathBuf, SweepSlot) -> io::Result<JoinHandle<()>>,
) {
    if let Err(err) = start(active.to_path_buf(), slot) {
        tracing::warn!(
            target: "zeroclaw_log",
            error = ?err,
            path = %active.display(),
            "log: could not start the orphan temp-file sweep thread"
        );
    }
}

fn start_sweep_thread(active: PathBuf, slot: SweepSlot) -> io::Result<JoinHandle<()>> {
    start_with(active, slot, |job| {
        thread::Builder::new()
            .name("zeroclaw-log-sweep".into())
            .spawn(job)
    })
}

/// Wraps the sweep, which owns `slot`, as a job for `spawn`. When `spawn` fails
/// it drops the job unrun, and with it the slot. The spawner is a parameter so a
/// test can make it fail.
fn start_with(
    active: PathBuf,
    slot: SweepSlot,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> io::Result<JoinHandle<()>>,
) -> io::Result<JoinHandle<()>> {
    spawn(Box::new(move || run_sweep(&active, slot)))
}

fn run_sweep(active: &Path, slot: SweepSlot) {
    // A clock outside the representable range gives `0`, which stamps every
    // name as "in the future", so nothing is deleted.
    let now_nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
    match sweep_orphans(active, now_nanos, ORPHAN_MIN_AGE, &SWEEP_THROTTLE) {
        Ok(report) => log_report(active, &report),
        Err(err) => tracing::warn!(
            target: "zeroclaw_log",
            error = ?err,
            path = %active.display(),
            "log: orphan temp-file sweep failed"
        ),
    }
    drop(slot);
}

/// One summary per pass, and nothing at all when there was nothing to report.
/// The ages are the clue to a producer that is still failing: a very young
/// orphan means a trim or migration was cut short recently.
fn log_report(active: &Path, report: &SweepReport) {
    let seen = report.deleted
        + report.kept_recent
        + report.kept_future
        + report.kept_not_regular
        + report.kept_owned
        + report.kept_changed
        + report.already_gone
        + report.errors;
    if seen == 0 {
        return;
    }
    tracing::info!(
        target: "zeroclaw_log",
        path = %active.display(),
        deleted = report.deleted,
        kept_recent = report.kept_recent,
        kept_future = report.kept_future,
        kept_not_regular = report.kept_not_regular,
        kept_owned = report.kept_owned,
        kept_changed = report.kept_changed,
        already_gone = report.already_gone,
        errors = report.errors,
        oldest_age_secs = report.oldest_age.map(|age| age.as_secs()),
        newest_age_secs = report.newest_age.map(|age| age.as_secs()),
        "log: orphan temp-file sweep finished"
    );
    if let Some(first) = &report.first_error {
        tracing::warn!(
            target: "zeroclaw_log",
            errors = report.errors,
            first_error = %first,
            "log: orphan temp-file sweep could not process some entries"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::temp_guard::parse_staged_temp;
    use crate::test_support::{CapturedWarnings, set_modified};

    /// A fixed "now" (2027-01-15 UTC), so ages are exact. A file's real
    /// modification time has nothing to do with it, so a test that seeds a file
    /// sets that time itself; one left at the real time would count as modified
    /// in the future once the real clock passes this date.
    const NOW: i64 = 1_800_000_000_000_000_000;
    const LOG: &str = "runtime-trace.jsonl";
    const NO_PAUSE: Throttle = Throttle {
        every: 256,
        pause: Duration::ZERO,
    };

    fn nanos_ago(age: Duration) -> i64 {
        NOW - i64::try_from(age.as_nanos()).unwrap()
    }

    fn active_in(dir: &Path) -> PathBuf {
        dir.join(LOG)
    }

    fn staging_of(dir: &Path) -> PathBuf {
        dir.join(STAGING_DIR_NAME)
    }

    /// Creates `name` in the staging directory of `dir` as a file last modified
    /// when the name says it was created, as a writer that wrote it and was
    /// then killed would leave it. A name that is not an orphan's keeps the
    /// modification time of now.
    fn seed(dir: &Path, name: &str) -> PathBuf {
        fs::create_dir_all(staging_of(dir)).unwrap();
        let path = staging_of(dir).join(name);
        fs::write(&path, "orphan\n").unwrap();
        if let Some(stamp) = parse_staged_temp(LOG, name).and_then(|n| u64::try_from(n).ok()) {
            set_modified(&path, UNIX_EPOCH + Duration::from_nanos(stamp));
        }
        path
    }

    fn modified_at(nanos: i64) -> SystemTime {
        UNIX_EPOCH + Duration::from_nanos(u64::try_from(nanos).unwrap())
    }

    /// Seeds an orphan whose name says it is `name_age` old and whose file was
    /// last modified `idle` ago. Returns its name.
    fn seed_idle(dir: &Path, name_age: Duration, idle: Duration) -> String {
        let name = format!("{LOG}.tmp.1.{}", nanos_ago(name_age));
        let path = seed(dir, &name);
        set_modified(&path, modified_at(nanos_ago(idle)));
        name
    }

    fn list(dir: &Path) -> BTreeSet<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }

    /// Names in the staging directory of `dir`.
    fn names(dir: &Path) -> BTreeSet<String> {
        list(&staging_of(dir))
    }

    fn only(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(|name| (*name).to_string()).collect()
    }

    fn orphan_name(pid: u32, age: Duration) -> String {
        format!("{LOG}.tmp.{pid}.{}", nanos_ago(age))
    }

    #[test]
    fn the_age_threshold_is_thirty_minutes() {
        // Pins the figure the operator docs promise (`logging.md` and
        // `observability.md` say 30 minutes). It checks the constant against
        // that promise, not the sweep's behavior; the tests below use the
        // constant itself.
        assert_eq!(ORPHAN_MIN_AGE, Duration::from_secs(30 * 60));
    }

    #[test]
    fn old_trim_and_migration_orphans_of_any_pid_are_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        fs::write(&active, "{\"n\":1}\n").unwrap();
        let age = ORPHAN_MIN_AGE + Duration::from_secs(3600);
        let old = nanos_ago(age);
        let own_pid = std::process::id();
        let orphans = [
            format!("{LOG}.tmp.{own_pid}.{old}"),
            format!("{LOG}.tmp.99999.{old}"),
            format!("{LOG}.migrate.{own_pid}.{old}"),
            format!("{LOG}.migrate.99999.{old}"),
        ];
        for name in &orphans {
            assert!(
                parse_staged_temp(LOG, name).is_some(),
                "test setup: {name} must be recognized as an orphan name"
            );
            seed(tmp.path(), name);
        }

        let report = sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.deleted, 4);
        assert!(names(tmp.path()).is_empty());
        assert_eq!(fs::read(&active).unwrap(), b"{\"n\":1}\n");
        assert_eq!(report.oldest_age, Some(age));
        assert_eq!(report.newest_age, Some(age));
    }

    #[test]
    fn long_filename_sweep_leaves_other_logs_and_raw_names_alone() {
        use crate::temp_guard::{TempKind, staged_temp_path};

        let tmp = tempfile::tempdir().unwrap();
        let name = format!("trace.{}", "x".repeat(230));
        let active = tmp.path().join(&name);
        let sibling = tmp.path().join(format!("trace.{}y", "x".repeat(229)));
        fs::write(&active, "active\n").unwrap();
        fs::write(&sibling, "sibling\n").unwrap();
        fs::create_dir(staging_of(tmp.path())).unwrap();
        let old = nanos_ago(ORPHAN_MIN_AGE * 2);
        let trim = staged_temp_path(&active, TempKind::Trim, old);
        let migration = staged_temp_path(&active, TempKind::Migrate, old);
        let other = staged_temp_path(&sibling, TempKind::Trim, old);
        // A log whose basename equals the compact digest cannot claim the
        // hashed staging namespace as its ordinary staging namespace.
        let compact_name = trim.file_name().unwrap().to_str().unwrap();
        let digest = compact_name.split('.').next().unwrap();
        let raw_log = tmp.path().join(digest);
        fs::write(&raw_log, "raw\n").unwrap();
        let raw = staged_temp_path(&raw_log, TempKind::Trim, old);
        for path in [&trim, &migration, &other, &raw] {
            fs::write(path, "orphan\n").unwrap();
            set_modified(path, modified_at(old));
        }
        let legacy = tmp.path().join(format!("trace.tmp.1.{old}"));
        fs::write(&legacy, "legacy\n").unwrap();
        set_modified(&legacy, modified_at(old));

        let raw_report = sweep_orphans(&raw_log, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();
        assert_eq!(raw_report.deleted, 1);
        assert!(!raw.exists());
        assert!(trim.exists());
        assert!(migration.exists());
        fs::write(&raw, "orphan\n").unwrap();
        set_modified(&raw, modified_at(old));

        let report = sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.deleted, 2);
        assert!(!trim.exists());
        assert!(!migration.exists());
        assert!(other.exists());
        assert!(raw.exists());
        assert!(legacy.exists());
        assert_eq!(fs::read_to_string(&active).unwrap(), "active\n");
        assert_eq!(fs::read_to_string(&sibling).unwrap(), "sibling\n");
    }

    #[test]
    fn a_recent_orphan_survives_and_the_threshold_is_inclusive() {
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        let just_under = orphan_name(1, ORPHAN_MIN_AGE - Duration::from_secs(1));
        let exactly = orphan_name(2, ORPHAN_MIN_AGE);
        for name in [&just_under, &exactly] {
            assert!(parse_staged_temp(LOG, name).is_some());
            seed(tmp.path(), name);
        }

        let report = sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.deleted, 1, "an orphan exactly at the threshold goes");
        assert_eq!(report.kept_recent, 1);
        assert_eq!(names(tmp.path()), BTreeSet::from([just_under]));
        assert_eq!(report.oldest_age, Some(ORPHAN_MIN_AGE));
        assert_eq!(
            report.newest_age,
            Some(ORPHAN_MIN_AGE - Duration::from_secs(1))
        );
    }

    #[test]
    fn a_name_stamped_in_the_future_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        let name = format!("{LOG}.tmp.1.{}", NOW + 3_600_000_000_000);
        assert!(parse_staged_temp(LOG, &name).is_some());
        seed(tmp.path(), &name);

        let report = sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.deleted, 0);
        assert_eq!(report.kept_future, 1);
        assert_eq!(names(tmp.path()), BTreeSet::from([name]));
    }

    #[test]
    fn a_name_stamped_zero_is_kept_because_its_age_is_unknown() {
        // A writer records `0` when its own clock was out of range. Read against
        // a normal clock that would look decades old.
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        let name = format!("{LOG}.tmp.1.0");
        assert!(parse_staged_temp(LOG, &name).is_some());
        seed(tmp.path(), &name);

        let report = sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.deleted, 0);
        assert_eq!(report.kept_future, 1);
        assert_eq!(names(tmp.path()), BTreeSet::from([name]));
    }

    #[test]
    fn an_old_name_on_a_file_that_was_modified_recently_is_kept() {
        // A file that is still being written has an old name but is not idle.
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        let name = seed_idle(tmp.path(), ORPHAN_MIN_AGE * 4, Duration::from_secs(60));

        let report = sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.deleted, 0);
        assert_eq!(report.kept_recent, 1);
        assert_eq!(names(tmp.path()), BTreeSet::from([name]));
    }

    #[test]
    fn a_recent_name_on_a_file_that_was_modified_long_ago_is_kept() {
        // A file copied back from a backup keeps its old modification time. Its
        // name says it was created a minute ago, so a producer that has not
        // locked it yet may own it: the name is a check of its own, not a
        // duplicate of the other.
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        let name = seed_idle(tmp.path(), Duration::from_secs(60), ORPHAN_MIN_AGE * 4);

        let report = sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.deleted, 0);
        assert_eq!(report.kept_recent, 1);
        assert_eq!(names(tmp.path()), BTreeSet::from([name]));
    }

    #[test]
    fn the_idle_threshold_is_inclusive() {
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        let idle_enough = seed_idle(tmp.path(), ORPHAN_MIN_AGE * 4, ORPHAN_MIN_AGE);
        let just_under = {
            let name = format!("{LOG}.tmp.2.{}", nanos_ago(ORPHAN_MIN_AGE * 5));
            let path = seed(tmp.path(), &name);
            set_modified(
                &path,
                modified_at(nanos_ago(ORPHAN_MIN_AGE - Duration::from_secs(1))),
            );
            name
        };

        let report = sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.deleted, 1, "idle for exactly the threshold goes");
        assert_eq!(report.kept_recent, 1);
        assert_eq!(names(tmp.path()), BTreeSet::from([just_under]));
        assert!(!staging_of(tmp.path()).join(idle_enough).exists());
    }

    #[test]
    fn a_modification_time_in_the_future_is_kept() {
        // The file system clock and the sweeping clock disagree, so how long the
        // file has been idle is not known.
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        let name = seed_idle(tmp.path(), ORPHAN_MIN_AGE * 4, Duration::ZERO);
        let path = staging_of(tmp.path()).join(&name);
        set_modified(&path, modified_at(NOW + 3_600_000_000_000));

        let report = sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.deleted, 0);
        assert_eq!(report.kept_future, 1);
        assert_eq!(names(tmp.path()), BTreeSet::from([name]));
    }

    /// Takes the ownership lock on `path` the way a producer does and returns
    /// the handle that holds it.
    fn own(path: &Path) -> fs::File {
        let owner = fs::OpenOptions::new().write(true).open(path).unwrap();
        owner.try_lock().expect("nobody owns the file yet");
        owner
    }

    #[test]
    fn a_file_whose_lock_is_held_is_kept_however_old_it_looks() {
        // The producer is alive: the name and the modification time both say
        // "abandoned long ago", but it holds the lock.
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        let name = seed_idle(tmp.path(), ORPHAN_MIN_AGE * 40, ORPHAN_MIN_AGE * 40);
        let owner = own(&staging_of(tmp.path()).join(&name));

        let report = sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.deleted, 0);
        assert_eq!(report.kept_owned, 1);
        assert_eq!(report.errors, 0);
        assert_eq!(names(tmp.path()), BTreeSet::from([name.clone()]));

        // Once the owner goes, the same file is an orphan.
        drop(owner);
        let report = sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();
        assert_eq!(report.deleted, 1);
        assert!(names(tmp.path()).is_empty());
    }

    #[test]
    fn a_file_that_cannot_be_locked_is_kept_and_reported() {
        // A file system without lock support (some network mounts) answers the
        // lock with an error, not with "held by someone else". Whether the file
        // has an owner is then unknown, and unknown is kept: deleting on it
        // would be the destructive choice.
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        let name = seed_idle(tmp.path(), ORPHAN_MIN_AGE * 40, ORPHAN_MIN_AGE * 40);
        let no_locks = crate::temp_guard::LockFailure::arm();

        let report = sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.deleted, 0);
        assert_eq!(report.errors, 1);
        assert!(
            report
                .first_error
                .as_deref()
                .is_some_and(|first| first.contains("locking is not supported")),
            "the cause must be reported: {:?}",
            report.first_error
        );
        assert_eq!(names(tmp.path()), BTreeSet::from([name]));

        // With locks available again, the same file is an orphan.
        drop(no_locks);
        let report = sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();
        assert_eq!(report.deleted, 1);
    }

    #[test]
    fn a_producer_paused_for_longer_than_the_threshold_keeps_its_file() {
        // Stopped (a suspended machine, a debugger) with its lock held and
        // nothing written for far longer than the threshold.
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        let name = seed_idle(tmp.path(), ORPHAN_MIN_AGE * 100, ORPHAN_MIN_AGE * 100);
        let _owner = own(&staging_of(tmp.path()).join(&name));
        // A sweeping clock a day ahead of the file's stamp as well.
        let later = NOW + 86_400_000_000_000;

        let report = sweep_orphans(&active, later, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.deleted, 0);
        assert_eq!(report.kept_owned, 1);
        assert_eq!(names(tmp.path()), BTreeSet::from([name]));
    }

    #[test]
    fn a_sweep_thread_that_cannot_start_is_a_warning_and_leaves_the_slot_free() {
        // `thread::Builder::spawn` can fail (no resources). The writer must go
        // on and say so, and a later request must be able to sweep.
        let _guard = crate::writer::WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        let slot = try_begin_sweep().expect("no sweep is running yet");
        let warnings = CapturedWarnings::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(warnings.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish();
        let mut asked_for = None;

        tracing::subscriber::with_default(subscriber, || {
            // The real wrapper with a spawner that fails: the slot must come
            // back because the unrun job is dropped, not because the test lets
            // go of it.
            start_or_warn(&active, slot, |path, slot| {
                asked_for = Some(path.clone());
                start_with(path, slot, |_job| {
                    Err(io::Error::other("injected: out of threads"))
                })
            });
        });

        assert_eq!(asked_for, Some(active));
        let warned = warnings.text();
        assert!(
            warned.contains("could not start the orphan temp-file sweep thread")
                && warned.contains("out of threads"),
            "the failure must be reported with its cause: {warned:?}"
        );
        assert!(
            try_begin_sweep().is_some(),
            "a sweep that never started must not hold the slot"
        );
    }

    #[test]
    fn only_the_exact_orphan_shape_is_ever_touched() {
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        let old = nanos_ago(ORPHAN_MIN_AGE * 4);
        let mut untouched = vec![
            format!("{LOG}.seq"),
            format!("other.jsonl.tmp.1.{old}"),
            format!("x{LOG}.tmp.1.{old}"),
            format!("{LOG}.bak.1.{old}"),
            format!("{LOG}.TMP.1.{old}"),
            format!("{LOG}.tmp.+1.{old}"),
            format!("{LOG}.tmp.-1.{old}"),
            format!("{LOG}.tmp..{old}"),
            format!("{LOG}.tmp.1.{old}.3"),
            format!("{LOG}.tmp.1.{old}0000000000000000000000"),
            format!("{LOG}.tmp.\u{661}.\u{662}"),
            format!("{LOG}.tmp.abc.def"),
            format!("{LOG}.tmp.1"),
            format!("{LOG}.tmp"),
            // The names earlier versions built next to the log: the stem, not
            // the file name, is the prefix. Not this sweep's to judge.
            format!("runtime-trace.tmp.1.{old}"),
            format!("runtime-trace.migrate.1.{old}"),
        ];
        // Windows drops a trailing dot from a name, so this one cannot exist there.
        if cfg!(unix) {
            untouched.push(format!("{LOG}.tmp.1."));
        }
        fs::write(&active, "log\n").unwrap();
        for name in &untouched {
            // `seed` sets the time only for a name it recognizes, and the
            // names here are not. Old enough that, were one taken for an
            // orphan, the sweep would remove it.
            let path = seed(tmp.path(), name);
            set_modified(&path, modified_at(nanos_ago(ORPHAN_MIN_AGE * 4)));
            assert!(
                parse_staged_temp(LOG, name).is_none(),
                "test setup: {name} must not be recognized as an orphan name"
            );
        }

        let report = sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.deleted, 0);
        assert_eq!(names(tmp.path()), untouched.iter().cloned().collect());
    }

    #[test]
    fn a_file_of_the_old_format_in_the_log_directory_is_never_touched() {
        // What earlier versions left next to the log. Nothing proves it is
        // ours, so the sweep does not look there at all.
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        fs::write(&active, "log\n").unwrap();
        let old = nanos_ago(ORPHAN_MIN_AGE * 40);
        let legacy = [
            format!("runtime-trace.tmp.1.{old}"),
            format!("runtime-trace.migrate.1.{old}"),
        ];
        for name in &legacy {
            let path = tmp.path().join(name);
            fs::write(&path, "legacy\n").unwrap();
            set_modified(&path, modified_at(old));
        }
        // The staging directory exists but is empty.
        fs::create_dir(staging_of(tmp.path())).unwrap();

        let report = sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report, SweepReport::default());
        let mut expected: BTreeSet<String> = legacy.iter().cloned().collect();
        expected.insert(LOG.to_string());
        expected.insert(STAGING_DIR_NAME.to_string());
        assert_eq!(list(tmp.path()), expected);
    }

    #[test]
    fn a_staged_name_outside_the_staging_directory_is_never_touched() {
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        fs::write(&active, "log\n").unwrap();
        let name = orphan_name(1, ORPHAN_MIN_AGE * 40);
        let loose = tmp.path().join(&name);
        fs::write(&loose, "loose\n").unwrap();
        set_modified(&loose, modified_at(nanos_ago(ORPHAN_MIN_AGE * 40)));
        fs::create_dir(staging_of(tmp.path())).unwrap();

        let report = sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.deleted, 0);
        assert!(
            loose.exists(),
            "the new name outside staging is not ours to judge"
        );
    }

    #[test]
    fn two_logs_in_one_directory_do_not_sweep_each_others_files() {
        // `x.jsonl` and `x.log` have the same stem; their temp names must not
        // be mistaken for one another.
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(staging_of(tmp.path())).unwrap();
        let old = nanos_ago(ORPHAN_MIN_AGE * 4);
        let mine = format!("x.jsonl.tmp.1.{old}");
        let theirs = format!("x.log.tmp.1.{old}");
        for name in [&mine, &theirs] {
            let path = staging_of(tmp.path()).join(name);
            fs::write(&path, "orphan\n").unwrap();
            set_modified(&path, modified_at(old));
        }

        let report =
            sweep_orphans(&tmp.path().join("x.jsonl"), NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.deleted, 1);
        assert_eq!(names(tmp.path()), BTreeSet::from([theirs]));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_with_an_orphan_name_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("logs");
        fs::create_dir(&dir).unwrap();
        fs::create_dir(staging_of(&dir)).unwrap();
        let outside = tmp.path().join("outside.txt");
        fs::write(&outside, "precious").unwrap();
        let name = orphan_name(1, ORPHAN_MIN_AGE * 4);
        assert!(parse_staged_temp(LOG, &name).is_some());
        let link = staging_of(&dir).join(&name);
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        let report = sweep_orphans(&active_in(&dir), NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.deleted, 0);
        assert_eq!(report.kept_not_regular, 1);
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link itself must still be there"
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "precious");
    }

    #[test]
    fn a_directory_with_an_orphan_name_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let name = orphan_name(1, ORPHAN_MIN_AGE * 4);
        assert!(parse_staged_temp(LOG, &name).is_some());
        fs::create_dir_all(staging_of(tmp.path())).unwrap();
        let dir_named_like_an_orphan = staging_of(tmp.path()).join(&name);
        fs::create_dir(&dir_named_like_an_orphan).unwrap();
        fs::write(dir_named_like_an_orphan.join("inner"), "keep").unwrap();

        let report = sweep_orphans(&active_in(tmp.path()), NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.deleted, 0);
        assert_eq!(report.kept_not_regular, 1);
        assert_eq!(
            fs::read_to_string(dir_named_like_an_orphan.join("inner")).unwrap(),
            "keep"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_staging_directory_that_is_a_link_is_refused_and_nothing_behind_it_is_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        // The link is relative and its target is inside the log directory, the
        // one case that `cap-std` alone follows: only `open_dir_nofollow`
        // refuses it.
        let dir = tmp.path().join("logs");
        let elsewhere = dir.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        let name = orphan_name(1, ORPHAN_MIN_AGE * 4);
        let victim = elsewhere.join(&name);
        fs::write(&victim, "not ours").unwrap();
        set_modified(&victim, modified_at(nanos_ago(ORPHAN_MIN_AGE * 4)));
        std::os::unix::fs::symlink("elsewhere", staging_of(&dir)).unwrap();

        let result = sweep_orphans(&active_in(&dir), NOW, ORPHAN_MIN_AGE, &NO_PAUSE);

        assert!(result.is_err(), "a linked staging directory is refused");
        assert_eq!(fs::read_to_string(&victim).unwrap(), "not ours");
    }

    #[test]
    fn thousands_of_old_orphans_are_all_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        fs::write(&active, "log\n").unwrap();
        let old = nanos_ago(ORPHAN_MIN_AGE * 4);
        for pid in 0..5000 {
            seed(tmp.path(), &format!("{LOG}.tmp.{pid}.{old}"));
        }

        let report = sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.deleted, 5000);
        assert_eq!(report.errors, 0);
        assert!(names(tmp.path()).is_empty());
        assert_eq!(list(tmp.path()), only(&[LOG, STAGING_DIR_NAME]));
    }

    #[test]
    fn a_directory_that_does_not_exist_yet_has_nothing_to_sweep() {
        // A fresh install has no log directory when the writer starts; the
        // writer creates it on its first write.
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("no-such-dir").join(LOG);

        let report = sweep_orphans(&missing, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report, SweepReport::default());
    }

    #[test]
    fn a_missing_staging_directory_is_not_an_error_and_is_not_created() {
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        fs::write(&active, "log\n").unwrap();

        let report = sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report, SweepReport::default());
        assert!(
            !staging_of(tmp.path()).exists(),
            "a sweep only looks: it never creates the directory"
        );
    }

    #[test]
    fn a_directory_that_cannot_be_listed_is_an_error_not_a_panic() {
        // The "directory" is a regular file, so opening it fails for a reason
        // other than not existing.
        let tmp = tempfile::tempdir().unwrap();
        let not_a_dir = tmp.path().join("state");
        fs::write(&not_a_dir, "a file where the log directory should be").unwrap();
        let active = not_a_dir.join(LOG);

        assert!(sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).is_err());
    }

    #[test]
    fn only_one_sweep_runs_at_a_time() {
        let _guard = crate::writer::WRITER_TEST_LOCK.lock();

        let first = try_begin_sweep().expect("no sweep is running yet");
        assert!(try_begin_sweep().is_none(), "a second sweep must not start");
        drop(first);
        assert!(try_begin_sweep().is_some(), "the slot is free again");
    }

    #[test]
    fn under_contention_no_two_sweeps_ever_hold_the_slot_at_once() {
        // Threads fight over the slot in a tight loop. The race that matters is
        // at each release: every waiting thread sees a free slot at the same
        // moment, and a check-then-set slot lets several of them through. Each
        // winner announces itself in `inside`, works for a moment, and leaves
        // `inside` before releasing the slot, so with a correct slot `inside`
        // is never above one.
        const THREADS: usize = 8;
        const TARGET: usize = 4000;
        let _guard = crate::writer::WRITER_TEST_LOCK.lock();
        let inside = AtomicUsize::new(0);
        let overlaps = AtomicUsize::new(0);
        let completed = AtomicUsize::new(0);
        let deadline = Instant::now() + Duration::from_secs(30);

        thread::scope(|scope| {
            for _ in 0..THREADS {
                scope.spawn(|| {
                    while completed.load(Ordering::Relaxed) < TARGET && Instant::now() < deadline {
                        let Some(slot) = try_begin_sweep() else {
                            std::hint::spin_loop();
                            continue;
                        };
                        if inside.fetch_add(1, Ordering::SeqCst) != 0 {
                            overlaps.fetch_add(1, Ordering::SeqCst);
                        }
                        for _ in 0..200 {
                            std::hint::spin_loop();
                        }
                        inside.fetch_sub(1, Ordering::SeqCst);
                        completed.fetch_add(1, Ordering::Relaxed);
                        drop(slot);
                    }
                });
            }
        });

        assert_eq!(
            overlaps.load(Ordering::SeqCst),
            0,
            "two sweeps held the slot at the same time"
        );
        assert!(
            completed.load(Ordering::Relaxed) >= TARGET,
            "the threads must have taken the slot {TARGET} times; did they hit the deadline?"
        );
        assert!(
            try_begin_sweep().is_some(),
            "the slot is free once the last winner is gone"
        );
    }

    /// Installs a callback that runs for each candidate right before its
    /// removal, and clears it on drop so a failing assertion cannot leak it
    /// into a later test on the same thread.
    ///
    /// The tests that use it change an entry while the sweep holds it open.
    /// That is how Unix behaves. On Windows a file that is open can be renamed
    /// or removed, but its name cannot be reused until the last handle closes
    /// (it stays delete-pending), so a test cannot put a new file under the
    /// same name there; they are Unix tests.
    #[cfg(unix)]
    struct BeforeRemove;

    #[cfg(unix)]
    impl BeforeRemove {
        fn install(callback: impl FnMut(&Path) + 'static) -> Self {
            BEFORE_REMOVE.with(|slot| *slot.borrow_mut() = Some(Box::new(callback)));
            Self
        }
    }

    #[cfg(unix)]
    impl Drop for BeforeRemove {
        fn drop(&mut self) {
            BEFORE_REMOVE.with(|slot| *slot.borrow_mut() = None);
        }
    }

    #[cfg(unix)]
    fn is_named(path: &Path, name: &str) -> bool {
        path.file_name().and_then(|n| n.to_str()) == Some(name)
    }

    #[cfg(unix)]
    #[test]
    fn a_file_removed_between_listing_and_deletion_is_not_a_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        let raced = orphan_name(1, ORPHAN_MIN_AGE * 4);
        let other = orphan_name(2, ORPHAN_MIN_AGE * 4);
        seed(tmp.path(), &raced);
        seed(tmp.path(), &other);
        // Another sweep, or the temp file's own guard, removes it after it was
        // listed and judged an orphan but before this sweep deletes it.
        let _hook = BeforeRemove::install({
            let raced = raced.clone();
            move |path| {
                if is_named(path, &raced) {
                    fs::remove_file(path).unwrap();
                }
            }
        });

        let report = sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.errors, 0, "a vanished file is not an error");
        assert_eq!(report.already_gone, 1);
        assert_eq!(report.deleted, 1, "the other orphan is still removed");
        assert!(names(tmp.path()).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_file_swapped_for_a_symlink_before_deletion_is_kept_and_the_target_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("logs");
        fs::create_dir(&dir).unwrap();
        let outside = tmp.path().join("outside.txt");
        fs::write(&outside, "precious").unwrap();
        let name = orphan_name(1, ORPHAN_MIN_AGE * 4);
        seed(&dir, &name);
        // Someone who can write into the staging directory swaps the regular
        // file for a link after the sweep opened and locked it.
        let _hook = BeforeRemove::install({
            let (name, outside) = (name.clone(), outside.clone());
            move |path| {
                if is_named(path, &name) {
                    fs::remove_file(path).unwrap();
                    std::os::unix::fs::symlink(&outside, path).unwrap();
                }
            }
        });

        let report = sweep_orphans(&active_in(&dir), NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.deleted, 0);
        assert_eq!(report.kept_changed, 1);
        assert_eq!(fs::read_to_string(&outside).unwrap(), "precious");
        assert!(
            fs::symlink_metadata(staging_of(&dir).join(&name))
                .unwrap()
                .file_type()
                .is_symlink(),
            "what the name points at now is not what was locked, so it stays"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_replaced_by_another_regular_file_before_deletion_is_kept() {
        // The candidate that was opened and locked is gone, and a different
        // regular file now has its name: deleting by name would delete that one.
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        let name = orphan_name(1, ORPHAN_MIN_AGE * 4);
        seed(tmp.path(), &name);
        let _hook = BeforeRemove::install({
            let name = name.clone();
            move |path| {
                if is_named(path, &name) {
                    fs::remove_file(path).unwrap();
                    fs::write(path, "someone else's file").unwrap();
                }
            }
        });

        let report = sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.deleted, 0);
        assert_eq!(report.kept_changed, 1);
        assert_eq!(
            fs::read_to_string(staging_of(tmp.path()).join(&name)).unwrap(),
            "someone else's file"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_swapped_for_a_directory_before_deletion_survives_and_does_not_stop_the_sweep() {
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        let swapped = orphan_name(1, ORPHAN_MIN_AGE * 4);
        let other = orphan_name(2, ORPHAN_MIN_AGE * 4);
        seed(tmp.path(), &swapped);
        seed(tmp.path(), &other);
        let _hook = BeforeRemove::install({
            let swapped = swapped.clone();
            move |path| {
                if is_named(path, &swapped) {
                    fs::remove_file(path).unwrap();
                    fs::create_dir(path).unwrap();
                    fs::write(path.join("inner"), "keep").unwrap();
                }
            }
        });

        let report = sweep_orphans(&active, NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert_eq!(report.errors, 0);
        assert_eq!(
            report.kept_changed, 1,
            "what was locked is not what the name is"
        );
        assert_eq!(report.deleted, 1, "the sweep goes on to the next orphan");
        assert_eq!(names(tmp.path()), BTreeSet::from([swapped.clone()]));
        assert_eq!(
            fs::read_to_string(staging_of(tmp.path()).join(&swapped).join("inner")).unwrap(),
            "keep"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_log_directory_replaced_during_the_sweep_does_not_redirect_the_deletion() {
        // The sweep holds the staging directory it opened. While it runs, the
        // log directory is moved away and an unrelated one is put in its place,
        // with files of the same names. Only the original is swept.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("logs");
        let moved = tmp.path().join("logs-moved");
        fs::create_dir(&dir).unwrap();
        let first = orphan_name(1, ORPHAN_MIN_AGE * 4);
        let second = orphan_name(2, ORPHAN_MIN_AGE * 4);
        seed(&dir, &first);
        seed(&dir, &second);
        let done = std::rc::Rc::new(std::cell::Cell::new(false));
        let _hook = BeforeRemove::install({
            let (dir, moved, names) = (dir.clone(), moved.clone(), [first.clone(), second.clone()]);
            let done = std::rc::Rc::clone(&done);
            move |_path| {
                if done.replace(true) {
                    return;
                }
                fs::rename(&dir, &moved).unwrap();
                fs::create_dir(&dir).unwrap();
                fs::create_dir(dir.join(STAGING_DIR_NAME)).unwrap();
                for name in &names {
                    fs::write(dir.join(STAGING_DIR_NAME).join(name), "the replacement").unwrap();
                }
            }
        });

        let report = sweep_orphans(&active_in(&dir), NOW, ORPHAN_MIN_AGE, &NO_PAUSE).unwrap();

        assert!(done.get(), "the directory was replaced during the sweep");
        assert_eq!(report.deleted, 2, "the original files are the ones removed");
        assert!(names(&moved).is_empty());
        assert_eq!(
            names(&dir),
            BTreeSet::from([first.clone(), second.clone()]),
            "the replacement directory keeps everything"
        );
        assert_eq!(
            fs::read_to_string(staging_of(&dir).join(&first)).unwrap(),
            "the replacement"
        );
    }

    fn seed_old_orphans(dir: &Path, count: u32) {
        let old = nanos_ago(ORPHAN_MIN_AGE * 4);
        for pid in 0..count {
            seed(dir, &format!("{LOG}.tmp.{pid}.{old}"));
        }
    }

    #[test]
    fn the_sweep_pauses_after_every_nth_removal() {
        let tmp = tempfile::tempdir().unwrap();
        seed_old_orphans(tmp.path(), 600);
        let throttle = Throttle {
            every: 256,
            pause: Duration::from_millis(7),
        };
        let mut pauses = Vec::new();

        let report = sweep_with_pause(
            &active_in(tmp.path()),
            NOW,
            ORPHAN_MIN_AGE,
            &throttle,
            |pause| pauses.push(pause),
        )
        .unwrap();

        assert_eq!(report.deleted, 600);
        assert_eq!(
            pauses,
            vec![Duration::from_millis(7); 2],
            "600 removals with a pause every 256 pause after the 256th and the 512th"
        );
    }

    #[test]
    fn a_throttle_of_zero_never_pauses_and_never_divides_by_zero() {
        let tmp = tempfile::tempdir().unwrap();
        seed_old_orphans(tmp.path(), 10);
        let throttle = Throttle {
            every: 0,
            pause: Duration::from_millis(7),
        };
        let mut pauses = Vec::new();

        let report = sweep_with_pause(
            &active_in(tmp.path()),
            NOW,
            ORPHAN_MIN_AGE,
            &throttle,
            |pause| pauses.push(pause),
        )
        .unwrap();

        assert_eq!(report.deleted, 10);
        assert!(pauses.is_empty());
    }

    /// Real-clock variant of the seeding, for the paths that read the clock
    /// themselves instead of taking `now` as a parameter.
    fn real_nanos_ago(age: Duration) -> i64 {
        chrono::Utc::now().timestamp_nanos_opt().unwrap() - i64::try_from(age.as_nanos()).unwrap()
    }

    #[test]
    fn the_background_thread_removes_orphans_and_frees_the_slot() {
        let _guard = crate::writer::WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        let old = format!("{LOG}.tmp.99999.{}", real_nanos_ago(ORPHAN_MIN_AGE * 4));
        let fresh = format!(
            "{LOG}.tmp.99999.{}",
            real_nanos_ago(Duration::from_secs(60))
        );
        seed(tmp.path(), &old);
        seed(tmp.path(), &fresh);
        let slot = try_begin_sweep().expect("no sweep is running yet");

        let handle = start_sweep_thread(active, slot).unwrap();
        handle.join().expect("the sweep thread must not panic");

        assert_eq!(names(tmp.path()), BTreeSet::from([fresh]));
        assert!(
            try_begin_sweep().is_some(),
            "a finished sweep must free the slot"
        );
    }

    #[test]
    fn the_background_thread_survives_an_unreadable_directory_and_frees_the_slot() {
        let _guard = crate::writer::WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let not_a_dir = tmp.path().join("state");
        fs::write(&not_a_dir, "a file where the log directory should be").unwrap();
        let active = not_a_dir.join(LOG);
        let slot = try_begin_sweep().expect("no sweep is running yet");

        let handle = start_sweep_thread(active, slot).unwrap();

        handle
            .join()
            .expect("a failed listing must not panic the sweep thread");
        assert!(try_begin_sweep().is_some());
    }

    #[test]
    fn a_directory_that_cannot_be_listed_is_reported_as_a_warning() {
        // The thread above cannot show it: a subscriber is per thread, so the
        // sweep runs here, on this one.
        let _guard = crate::writer::WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let not_a_dir = tmp.path().join("state");
        fs::write(&not_a_dir, "a file where the log directory should be").unwrap();
        let active = not_a_dir.join(LOG);
        let slot = try_begin_sweep().expect("no sweep is running yet");
        let warnings = CapturedWarnings::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(warnings.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish();

        tracing::subscriber::with_default(subscriber, || run_sweep(&active, slot));

        let warned = warnings.text();
        assert!(
            warned.contains("orphan temp-file sweep failed"),
            "an unlistable directory must be reported: {warned:?}"
        );
        assert!(try_begin_sweep().is_some(), "and the slot must be free");
    }

    #[test]
    fn a_sweep_requested_while_another_runs_is_skipped() {
        let _guard = crate::writer::WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let active = active_in(tmp.path());
        let old = format!("{LOG}.tmp.99999.{}", real_nanos_ago(ORPHAN_MIN_AGE * 4));
        let path = seed(tmp.path(), &old);
        let running = try_begin_sweep().expect("no sweep is running yet");

        spawn_orphan_sweep(&active);
        assert!(
            path.exists(),
            "a config reload during a sweep must not start a second one"
        );

        drop(running);
        spawn_orphan_sweep(&active);
        assert!(
            !path.exists(),
            "once the first sweep is done the next request runs"
        );
    }
}
