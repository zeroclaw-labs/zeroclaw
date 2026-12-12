//! JSONL append-only writer + rolling rotation.
//!
//! RAM contract: a single event lands in two allocations (the JSON line
//! that goes to disk + the `serde_json::Value` clone that goes to the
//! broadcast hook). Rolling trim streams one line of bytes at a time into a
//! temp file.
//!
//! ## Hot-path write concurrency model
//!
//! Disk persistence runs on a dedicated `std::thread` named
//! `zeroclaw-log-writer` so `record_event` does not block on file I/O
//! or fsync. The async runtime emits an event by serializing it once
//! and `try_send`-ing onto a bounded `std::sync::mpsc::sync_channel`;
//! when the channel is full (worker is slow or disk is stalled) the
//! event is dropped with a `tracing::warn!` so a single slow disk
//! cannot wedge an agent turn. The worker re-opens the active file
//! per write (matching the prior single-threaded semantics — required
//! because rolling trim and size-based rotation rename the file out
//! from under an open handle), runs the rotation hooks inline, and
//! calls `sync_all` on a periodic cadence (every
//! `SYNC_EVERY_N_WRITES` writes or `SYNC_INTERVAL` of wall-clock
//! time, whichever comes first). This trades per-event durability
//! (the prior behaviour was `sync_data` after every write) for bounded
//! write latency: a process crash may lose up to one sync interval of
//! pending writes.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Utc};

use crate::broadcast::current_broadcast_hook;
use crate::config::{LlmRequestPayloadPolicy, LogConfig, ResolvedPolicy, StoragePolicy};
use crate::event::LogEvent;
use crate::migrate;
use crate::observer_bridge;
use crate::reader::{ArchiveOrder, SEQ_WIDTH, list_archives, split_base_ext};
use crate::temp_guard::create_exclusive_temp;
use anyhow::{Context, Result};
use serde_json::Value;

/// Top-level marker stamped onto a broadcast frame when it carries
/// `ephemeral_attributes` (short-lived pairing secrets deep-merged into the
/// live copy). Broadcast consumers use it to withhold the frame from any
/// stream that is not bearer-authenticated — the frame's secrets must fail
/// closed rather than ride an unauthenticated `/api/events` subscriber. It is
/// stamped only on the broadcast copy (never the persisted value, which drops
/// `ephemeral_attributes` via `serde(skip)`) and is stripped by the SSE layer
/// before delivery, so the public event shape is unchanged.
pub const EPHEMERAL_BROADCAST_MARKER: &str = "_ephemeral_credentials";

/// Capacity of the bounded mpsc between `record_event` and the worker.
/// Sized for high-throughput agent turns (each turn can emit 20-100 events)
/// while keeping the queue's RSS footprint bounded. When the queue is full
/// the producer drops the event with a `tracing::warn!` rather than
/// blocking the async task.
const QUEUE_CAPACITY: usize = 1024;

/// Worker calls `sync_all` after every N successful writes (in addition
/// to the wall-clock cadence below). Tuned so a steady-state event stream
/// of 1000 events/sec still gets ~10 fsyncs/sec.
const SYNC_EVERY_N_WRITES: u64 = 100;

/// Worker calls `sync_all` at least this often in wall-clock time even if
/// `SYNC_EVERY_N_WRITES` has not been reached. Bounds the data-loss window
/// under a slow trickle of events.
const SYNC_INTERVAL: Duration = Duration::from_secs(1);

/// Maximum time the worker blocks on `recv_timeout` between idle ticks.
/// Kept short so shutdown is prompt and the periodic sync interval is
/// honoured even when no events are flowing.
const IDLE_TICK: Duration = Duration::from_millis(50);

/// How long re-init waits before warning that the previous writer is slow to
/// stop. The warning is not permission to install a second writer for the same
/// path: reload continues waiting to preserve exclusive ownership.
const SHUTDOWN_WARN_AFTER: Duration = Duration::from_millis(500);

/// How far a `Rolling` file may run past `max_entries` before it is trimmed,
/// as a divisor of `max_entries`: 4 lets it hold a quarter more. Trimming
/// rewrites the whole retained window, so this is what spreads one rewrite
/// over many appends instead of paying for it on each. See
/// `trim_rolling_window`.
const ROLLING_TRIM_SLACK_DIVISOR: usize = 4;

/// `WorkerState::rolling_rows` when the worker holds no current count: at
/// start, after a trim, and after a failed write.
const ROLLING_ROWS_UNKNOWN: u64 = u64::MAX;

/// A unit of work sent from the async runtime to the disk-persistence
/// worker. The `Value` payload is unavoidable because we serialize once
/// on the producer side to keep the queue small.
enum WriterJob {
    /// Serialize-and-write a single event to the log file.
    Write(Value),
    /// Block until the worker has drained all previously-queued jobs and
    /// completed a `sync_all`. Acks via a rendezvous channel.
    Flush(SyncSender<Result<()>>),
    /// Acks once every earlier job has been handled. With `sync`, the active
    /// file is synced first if a write has landed since its last sync; unlike
    /// `Flush`, a file with nothing unsynced is not touched.
    Drain {
        ack: SyncSender<Result<()>>,
        sync: bool,
    },
    /// Drain all earlier jobs, sync the active file, and exit. Re-init uses
    /// the acknowledgement to establish a quiescent migration boundary.
    Shutdown(SyncSender<()>),
    #[cfg(test)]
    Pause {
        entered: SyncSender<()>,
        release: Receiver<()>,
    },
}

/// Set when the worker thread has exited (panic or normal). Used by
/// `flush_for_test` to short-circuit on a dead worker rather than block.
type WorkerDead = Arc<AtomicBool>;

/// Per-worker state (no `tx` — the worker is the consumer, not a producer).
/// The `policy` and `worker_dead` fields are shared with the producer-facing
/// [`WriterState`].
struct WorkerState {
    policy: ResolvedPolicy,
    worker_dead: WorkerDead,
    /// Non-empty JSONL lines written to the *current* active segment since
    /// the last rotation. Reset to `0` whenever `rotate_active` runs
    /// (date, size, or entry-count trigger). Seeded at worker startup by
    /// counting the existing active file so a restart resumes the correct
    /// count instead of rotating prematurely (or too late) after reload.
    line_count: AtomicU64,
    /// Non-empty JSONL lines in the active file under `Rolling`, as this
    /// worker last knew it. The file is the source of truth; this is the
    /// count read from it, advanced once per append so that an append does
    /// not have to read the file again. `ROLLING_ROWS_UNKNOWN` when the
    /// worker starts, after every trim, and after a failed write, so the
    /// next append reads the file instead of trusting a count that may have
    /// gone stale. Nothing reads it under any other policy.
    rolling_rows: AtomicU64,
    /// Sequence number for the next archive this writer creates.
    ///
    /// Stamped into the archive name so segment order is fixed at write time
    /// rather than inferred by a reader from mtimes. Under a policy that owns
    /// archives it is seeded at startup from the highest number already on
    /// disk and the best-effort high-water sidecar, so the series normally
    /// keeps increasing across restarts and reloads even after retention
    /// removes older archives. Under any other policy nothing reads it and it
    /// holds a placeholder (see `initial_archive_seq`).
    next_archive_seq: AtomicU64,
    unsettled: Arc<Unsettled>,
    /// How many times `sync_active_file` has run for this worker.
    #[cfg(test)]
    sync_attempts: AtomicU64,
    /// Test seam: while set, `sync_active_file` fails.
    #[cfg(test)]
    fail_syncs: AtomicBool,
    /// Test seam: while set, the worker does not sync on its own, so that a
    /// test can count the syncs it asked for.
    #[cfg(test)]
    no_periodic_sync: AtomicBool,
}

/// Producer-facing state. The `tx` sender is NOT shared with the worker
/// so the channel's [`Disconnected`](std::sync::mpsc::TrySendError::Disconnected)
/// exit path can fire once the last producer drops their sender.
struct WriterState {
    policy: ResolvedPolicy,
    tx: SyncSender<WriterJob>,
    worker_dead: WorkerDead,
}

static WRITER: OnceLock<parking_lot::RwLock<Option<Arc<WriterState>>>> = OnceLock::new();
static REINIT_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// What the log writers owe a caller that asks: writes that failed and that
/// no delivered answer has reported, and a file a writer left unsynced when
/// it exited. The installed writers share one of these for the process
/// (`process_unsettled`), so that a reload replacing the worker loses
/// neither.
#[derive(Default)]
struct Unsettled {
    /// Writes that failed since the last answer that was delivered.
    failed_writes: AtomicU64,
    /// What the most recent of them failed with.
    last_failure: parking_lot::Mutex<Option<String>>,
    /// The active files of writers that exited with writes on them that
    /// their last sync did not cover. The next writer of one of these files
    /// takes that sync over.
    unsynced_at_exit: parking_lot::Mutex<Vec<PathBuf>>,
}

impl Unsettled {
    fn write_failed(&self, cause: String) {
        *self.last_failure.lock() = Some(cause);
        self.failed_writes.fetch_add(1, Ordering::AcqRel);
    }

    /// For a test that installs a writer: what an earlier test left in the
    /// process's ledger is not this one's to report.
    #[cfg(test)]
    fn clear(&self) {
        self.failed_writes.store(0, Ordering::Release);
        *self.last_failure.lock() = None;
        self.unsynced_at_exit.lock().clear();
    }

    /// What a caller is told while `failed` writes are outstanding.
    fn failed_writes_error(&self, failed: u64) -> anyhow::Error {
        let last = self.last_failure.lock().clone().unwrap_or_default();
        anyhow::anyhow!("{failed} write(s) to the log failed; the last error was: {last}")
    }
}

fn process_unsettled() -> Arc<Unsettled> {
    static UNSETTLED: OnceLock<Arc<Unsettled>> = OnceLock::new();
    Arc::clone(UNSETTLED.get_or_init(Arc::default))
}
static HANDOFF_BUFFER: OnceLock<parking_lot::Mutex<Option<Vec<Value>>>> = OnceLock::new();

fn slot() -> &'static parking_lot::RwLock<Option<Arc<WriterState>>> {
    WRITER.get_or_init(|| parking_lot::RwLock::new(None))
}

fn current_state() -> Option<Arc<WriterState>> {
    slot().read().clone()
}

pub fn init_from_config(config: &LogConfig, workspace_dir: &Path) {
    init_from_config_with_migration(
        config,
        workspace_dir,
        migrate::migrate_legacy_jsonl_in_place,
    );
}

fn init_from_config_with_migration<F>(config: &LogConfig, workspace_dir: &Path, migrate_file: F)
where
    F: FnOnce(&Path) -> Result<()>,
{
    init_from_config_with_migration_and_shutdown_warning(
        config,
        workspace_dir,
        migrate_file,
        SHUTDOWN_WARN_AFTER,
    );
}

fn init_from_config_with_migration_and_shutdown_warning<F>(
    config: &LogConfig,
    workspace_dir: &Path,
    migrate_file: F,
    shutdown_warn_after: Duration,
) where
    F: FnOnce(&Path) -> Result<()>,
{
    let _reinit_guard = REINIT_LOCK.lock();
    let policy = ResolvedPolicy::from_config(config, workspace_dir);

    // Route writes emitted during reload into a temporary buffer. Taking this
    // lock before removing the old writer closes the race with producers that
    // are about to clone its sender.
    *handoff_buffer().lock() = Some(Vec::new());

    shutdown_current_writer(shutdown_warn_after);

    if policy.storage.is_enabled()
        && policy.path.exists()
        && let Err(err) = migrate_file(&policy.path)
    {
        tracing::warn!(
            target: "zeroclaw_log",
            error = ?err,
            path = %policy.path.display(),
            "log: legacy JSONL migration failed; daemon continuing with mixed-shape file"
        );
    }
    let (tx, rx) = sync_channel::<WriterJob>(QUEUE_CAPACITY);
    let worker_dead: WorkerDead = Arc::new(AtomicBool::new(false));

    if policy.storage.is_enabled() {
        let initial_line_count = if policy.max_entries_per_segment > 0 {
            seed_line_count(&policy.path)
        } else {
            0
        };
        let worker_state = Arc::new(WorkerState {
            policy: policy.clone(),
            worker_dead: Arc::clone(&worker_dead),
            line_count: AtomicU64::new(initial_line_count),
            rolling_rows: AtomicU64::new(ROLLING_ROWS_UNKNOWN),
            next_archive_seq: AtomicU64::new(initial_archive_seq(&policy)),
            unsettled: process_unsettled(),
            #[cfg(test)]
            sync_attempts: AtomicU64::new(0),
            #[cfg(test)]
            fail_syncs: AtomicBool::new(false),
            #[cfg(test)]
            no_periodic_sync: AtomicBool::new(false),
        });
        spawn_worker(rx, worker_state);
    } else {
        // No worker will ever run for a disabled policy; mark dead so
        // flush_for_test / re-init waiters do not spin on a false flag.
        worker_dead.store(true, Ordering::Release);
        drop(rx);
    }

    let state = Arc::new(WriterState {
        policy,
        tx,
        worker_dead,
    });
    *slot().write() = Some(Arc::clone(&state));

    // Keep the handoff lock while replaying so no later producer can overtake
    // an event accepted during reload.
    let mut handoff = handoff_buffer().lock();
    let buffered = handoff.take().unwrap_or_default();
    for value in buffered {
        try_persist(&state, value);
    }
}

fn handoff_buffer() -> &'static parking_lot::Mutex<Option<Vec<Value>>> {
    HANDOFF_BUFFER.get_or_init(|| parking_lot::Mutex::new(None))
}

/// Remove the currently installed writer (if any), drain its queue, and wait
/// for the worker to sync and exit. The explicit shutdown job does not depend
/// on temporary `Arc<WriterState>` clones releasing their senders.
fn shutdown_current_writer(warn_after: Duration) {
    let previous = slot().write().take();
    let Some(prev) = previous else {
        return;
    };
    if prev.worker_dead.load(Ordering::Acquire) {
        return;
    }

    let (ack_tx, ack_rx) = sync_channel(0);
    let start = Instant::now();
    let mut shutdown = WriterJob::Shutdown(ack_tx);
    let mut warned_while_queued = false;
    loop {
        match prev.tx.try_send(shutdown) {
            Ok(()) => break,
            Err(TrySendError::Full(job)) if start.elapsed() < warn_after => {
                shutdown = job;
                thread::sleep(Duration::from_millis(1));
            }
            Err(TrySendError::Full(job)) => {
                tracing::warn!(
                    target: "zeroclaw_log",
                    "log: previous writer queue did not drain within {:?}; waiting to preserve exclusive ownership",
                    warn_after
                );
                warned_while_queued = true;
                if prev.tx.send(job).is_err() {
                    return;
                }
                break;
            }
            Err(TrySendError::Disconnected(_)) => return,
        }
    }
    drop(prev);

    if warned_while_queued {
        let _ = ack_rx.recv();
        return;
    }

    let remaining = warn_after.saturating_sub(start.elapsed());
    if ack_rx.recv_timeout(remaining).is_ok() {
        return;
    }

    tracing::warn!(
        target: "zeroclaw_log",
        "log: previous writer worker did not exit within {:?}; waiting to preserve exclusive ownership",
        warn_after
    );
    let _ = ack_rx.recv();
}

/// Spawn the disk-persistence worker thread. The worker owns the active
/// log file handle and processes `WriterJob`s until either the channel
/// closes (all senders dropped) or the process exits. On normal exit the
/// worker performs a final `sync_all` so any pending writes are durable.
fn spawn_worker(rx: Receiver<WriterJob>, state: Arc<WorkerState>) {
    let dead = Arc::clone(&state.worker_dead);
    let builder = thread::Builder::new().name("zeroclaw-log-writer".into());
    if let Err(err) = builder.spawn(move || worker_main(rx, state)) {
        tracing::warn!(
            target: "zeroclaw_log",
            error = %err,
            "log: failed to spawn zeroclaw-log-writer thread; persistence disabled"
        );
        dead.store(true, Ordering::Release);
    }
}

fn worker_main(rx: Receiver<WriterJob>, state: Arc<WorkerState>) {
    // Writes that landed since the last sync that succeeded. A failed sync
    // leaves the count alone: those writes are still not known to be durable.
    let mut writes_since_sync: u64 = 0;
    let mut last_sync = Instant::now();
    let mut last_sync_failed = false;
    let mut shutdown_ack = None;
    // A previous writer, or a write that failed partway, may have left a
    // record without its line terminator.
    let mut check_tail = true;

    // A writer that exited with writes on this file that its last sync did
    // not cover leaves that sync to this one. Other files stay noted, each
    // for a writer of that file: syncing one from here would make this
    // file's events wait on the other one's disk.
    {
        let mut left = state.unsettled.unsynced_at_exit.lock();
        if let Some(own) = left.iter().position(|path| *path == state.policy.path) {
            left.swap_remove(own);
            // Unsynced, as after a failed sync.
            writes_since_sync = 1;
            last_sync_failed = true;
        }
    }

    loop {
        let job = match rx.recv_timeout(IDLE_TICK) {
            Ok(job) => Some(job),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };

        if let Some(job) = job {
            match job {
                WriterJob::Write(value) => {
                    if let Err(err) = write_one(&state, &value, check_tail) {
                        check_tail = true;
                        // The failure may have landed part of a row, or none.
                        state
                            .rolling_rows
                            .store(ROLLING_ROWS_UNKNOWN, Ordering::Relaxed);
                        tracing::warn!(
                            target: "zeroclaw_log_internal",
                            error = ?err,
                            path = %state.policy.path.display(),
                            "log: worker write failed"
                        );
                        state.unsettled.write_failed(format!("{err:#}"));
                        // The row may be in the file all the same: the
                        // failure can come from the trim or rotation that
                        // follows the append. It counts as unsynced.
                        writes_since_sync += 1;
                    } else {
                        check_tail = false;
                        writes_since_sync += 1;
                    }
                }
                WriterJob::Flush(ack) => {
                    let result = sync_active_file(&state);
                    if let Err(err) = &result {
                        tracing::warn!(
                            target: "zeroclaw_log_internal",
                            error = ?err,
                            "log: worker flush sync_all failed"
                        );
                    }
                    last_sync_failed = result.is_err();
                    if result.is_ok() {
                        writes_since_sync = 0;
                    }
                    last_sync = Instant::now();
                    let _ = ack.send(result);
                }
                WriterJob::Drain { ack, sync } => {
                    // Every job queued before this one has been handled.
                    // With nothing unsynced there is nothing a sync would
                    // add, and no reason to create a file never written to.
                    let synced = if sync && writes_since_sync > 0 {
                        let synced = sync_active_file(&state);
                        if let Err(err) = &synced {
                            tracing::warn!(
                                target: "zeroclaw_log_internal",
                                error = ?err,
                                "log: worker drain sync_all failed"
                            );
                        }
                        last_sync_failed = synced.is_err();
                        if synced.is_ok() {
                            writes_since_sync = 0;
                        }
                        last_sync = Instant::now();
                        synced
                    } else {
                        Ok(())
                    };
                    // The answer is about the writes, not only the sync: one
                    // that failed is not made good by a sync.
                    let failed = state.unsettled.failed_writes.load(Ordering::Acquire);
                    let result = if failed > 0 {
                        Err(state.unsettled.failed_writes_error(failed))
                    } else {
                        synced
                    };
                    // A requester that stopped waiting did not hear this, so
                    // the count stays for the next one that asks.
                    if ack.send(result).is_ok() {
                        state
                            .unsettled
                            .failed_writes
                            .fetch_sub(failed, Ordering::AcqRel);
                    }
                }
                WriterJob::Shutdown(ack) => {
                    shutdown_ack = Some(ack);
                    break;
                }
                #[cfg(test)]
                WriterJob::Pause { entered, release } => {
                    let _ = entered.send(());
                    let _ = release.recv();
                }
            }
        }

        // After a failed sync the count stays above the threshold, so the
        // next attempt waits for the interval instead of running on every job.
        let sync_due = if last_sync_failed {
            last_sync.elapsed() >= SYNC_INTERVAL
        } else {
            writes_since_sync >= SYNC_EVERY_N_WRITES || last_sync.elapsed() >= SYNC_INTERVAL
        };
        #[cfg(test)]
        let sync_due = sync_due && !state.no_periodic_sync.load(Ordering::Acquire);
        if writes_since_sync > 0 && sync_due {
            match sync_active_file(&state) {
                Ok(()) => {
                    writes_since_sync = 0;
                    last_sync_failed = false;
                }
                Err(err) => {
                    tracing::warn!(
                        target: "zeroclaw_log_internal",
                        error = ?err,
                        "log: worker periodic sync_all failed"
                    );
                    last_sync_failed = true;
                }
            }
            last_sync = Instant::now();
        }
    }

    // Channel closed or an ordered shutdown was requested. Final sync so any
    // writes pulled from the queue land on disk before exit is acknowledged.
    // If it fails with writes still unsynced, the writer that replaces this
    // one takes the sync over.
    if sync_active_file(&state).is_err() && writes_since_sync > 0 {
        let mut left = state.unsettled.unsynced_at_exit.lock();
        if !left.contains(&state.policy.path) {
            left.push(state.policy.path.clone());
        }
    }
    state.worker_dead.store(true, Ordering::Release);
    if let Some(ack) = shutdown_ack {
        let _ = ack.send(());
    }
}

/// Serialize + write one event. Opens the active file fresh, runs the
/// rotation hooks inline (so they can rename the file out from under
/// the next write), and drops the handle on return. No `sync_data` —
/// durability is the worker's periodic `sync_all`.
fn write_one(state: &Arc<WorkerState>, value: &Value, check_tail: bool) -> Result<()> {
    // Date-boundary rotation runs *before* the append so a new day's
    // first event lands in a fresh file. Idempotent when no rotation
    // is needed.
    if state.policy.storage == StoragePolicy::Rotating {
        if maybe_rotate_for_date(state)? {
            state.line_count.store(0, Ordering::Relaxed);
        }
        // The counter is seeded from the existing active file at startup, so
        // a file that already sits at (or above) the cap — an operator
        // enabling this mode on an existing log, or a reload from another
        // policy — must rotate *before* this append. Rotating only after the
        // append would leave `cap + 1` entries in the archive and break the
        // "maximum N entries per segment" contract. A freshly rotated file
        // has count 0, so this is a no-op on the steady-state path.
        if maybe_rotate_for_entry_count(state)? {
            state.line_count.store(0, Ordering::Relaxed);
        }
    }
    let mut file = open_active_file(state)?;
    // Read after the pre-append rotations so adding the separator cannot
    // change the timestamp used to decide which day owns the old file.
    let needs_separator = if check_tail && file.metadata()?.len() != 0 {
        match has_unterminated_tail(&state.policy.path) {
            Ok(needs_separator) => needs_separator,
            Err(err) => {
                tracing::warn!(
                    target: "zeroclaw_log_internal",
                    error = ?err,
                    path = %state.policy.path.display(),
                    "log: could not inspect the last row before append"
                );
                // Read access can be unavailable even when the writer can append.
                // A separator still isolates the new event from any partial row.
                true
            }
        }
    } else {
        false
    };
    {
        let mut writer = BufWriter::new(&mut file);
        if needs_separator {
            writer
                .write_all(b"\n")
                .context("terminating the last log row before append")?;
        }
        write_jsonl_line(&mut writer, value)?;
        writer.flush()?;
    }
    match state.policy.storage {
        StoragePolicy::Rolling => trim_rolling_window(state)?,
        StoragePolicy::Rotating => {
            state.line_count.fetch_add(1, Ordering::Relaxed);
            // Triggers are mutually exclusive per write: the first one that
            // fires rotates the file and resets the count, so a later
            // trigger in the same call never fires against a stale file.
            if maybe_rotate_for_size(state)? || maybe_rotate_for_entry_count(state)? {
                state.line_count.store(0, Ordering::Relaxed);
            }
        }
        StoragePolicy::None | StoragePolicy::Full => {}
    }
    Ok(())
}

/// Open or create the active file, then call `sync_all`. Used by explicit
/// flush, periodic sync after successful writes, and best-effort shutdown sync.
fn sync_active_file(state: &Arc<WorkerState>) -> Result<()> {
    #[cfg(test)]
    {
        state.sync_attempts.fetch_add(1, Ordering::AcqRel);
        if state.fail_syncs.load(Ordering::Acquire) {
            anyhow::bail!("injected sync failure");
        }
    }
    let file = open_active_file(state)?;
    file.sync_all()
        .with_context(|| format!("syncing log file {}", state.policy.path.display()))?;
    Ok(())
}

/// Open or create the active log file in append mode with Unix mode 0o600.
fn open_active_file(state: &Arc<WorkerState>) -> Result<File> {
    if let Some(parent) = state.policy.path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating log directory {}", parent.display()))?;
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(&state.policy.path)
        .with_context(|| format!("opening log file {}", state.policy.path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&state.policy.path, fs::Permissions::from_mode(0o600));
    }
    Ok(file)
}

fn has_unterminated_tail(path: &Path) -> Result<bool> {
    let mut file = File::open(path).context("opening the active log to read its last byte")?;
    file.seek(SeekFrom::End(-1))
        .context("seeking to the last byte of the active log")?;
    let mut last_byte = [0];
    file.read_exact(&mut last_byte)
        .context("reading the last byte of the active log")?;
    Ok(last_byte != *b"\n")
}

/// Public accessor for the canonical log file path. Used by the gateway's
/// `/api/logs` endpoint to know which file to stream.
pub fn runtime_trace_path() -> Option<PathBuf> {
    current_state().map(|s| s.policy.path.clone())
}

/// The canonical *active* log file path: the path the currently installed
/// writer actually persists to, or `None` when persistence is disabled at the
/// writer layer. Unlike [`runtime_trace_path`], this is `None` when
/// `storage` is disabled, so consumers that gate the path on "is persistence
/// active?" read one source of truth (the writer state) instead of mixing a
/// runtime config snapshot with the writer state.
pub fn active_log_path() -> Option<PathBuf> {
    current_state()
        .filter(|s| s.policy.storage.is_enabled())
        .map(|s| s.policy.path.clone())
}

/// The active log path paired with whether the installed storage policy owns
/// timestamped archives. `None` when persistence is disabled at the writer
/// layer, matching [`active_log_path`].
///
/// Query entry points need both halves: the path says *where* to read, and the
/// flag says whether archives next to it are part of this policy's logical
/// stream. Reading the flag from the same writer state that produced the path
/// keeps the two consistent; deriving it from a separate config snapshot could
/// disagree with the writer actually running.
pub fn active_log_query_scope() -> Option<(PathBuf, bool)> {
    current_state()
        .filter(|s| s.policy.storage.is_enabled())
        .map(|s| (s.policy.path.clone(), s.policy.storage.reads_archives()))
}

/// Wait for the active persistence writer's ordered flush acknowledgement.
///
/// Disabled persistence is a no-op. The final sync and worker errors are
/// reported; this is not a successful-delivery receipt for each queued event.
pub fn flush() -> Result<()> {
    let Some(state) = current_state() else {
        return Ok(());
    };
    if !state.policy.storage.is_enabled() {
        return Ok(());
    }
    if state.worker_dead.load(Ordering::Acquire) {
        anyhow::bail!("log writer worker is not running");
    }
    let (ack_tx, ack_rx) = sync_channel(0);
    state
        .tx
        .send(WriterJob::Flush(ack_tx))
        .map_err(|_| anyhow::anyhow!("log writer worker disconnected before flush request"))?;
    ack_rx
        .recv()
        .context("log writer worker disconnected before reporting flush result")?
}

/// Compatibility entry point for callers using the original test helper.
pub fn flush_for_test() -> Result<()> {
    flush()
}

/// Give the writer at most `limit` to handle everything queued for it.
///
/// For a process that is about to exit. The worker is a detached thread, so
/// events still in its queue when the process ends are never written. This
/// does not sync: what has been written survives the process ending, and a
/// sync on every exit would cost each short-lived command a disk flush. Use
/// [`flush_within`] where the rows should also survive the machine going
/// down.
///
/// `Ok` means the worker has handled every job queued before the call, and
/// no write has failed since the last answer a caller received. It is an
/// error if one has: a write that could not put its row in the file, or
/// whose trim or rotation failed afterwards. The error carries the count and
/// the most recent cause. It says nothing about an event that never reached
/// the queue. A reload in progress is waited for first, within the limit,
/// so that events it is carrying over are covered too. Events recorded by
/// other threads after the call are not: stop what records them first.
/// When the limit passes it returns an error and the caller decides what to
/// do; it cannot hang on a disk that has stalled.
///
/// Disabled persistence is a no-op: it answers `Ok`, and what a writer left
/// unreported before persistence was turned off stays as it is.
pub fn drain_within(limit: Duration) -> Result<()> {
    barrier_within(limit, false)
}

/// [`drain_within`], and then a sync of the active file if a write has landed
/// since its last sync that succeeded. Unlike [`flush`] it is bounded, and
/// it does not sync when nothing is unsynced.
///
/// The sync is of the active file, which it opens, and so creates if
/// rotation has just moved the last rows aside. A segment that a rotation
/// moved aside since its last sync is not synced by this, as it is not by
/// the periodic sync. A failed sync is an error, and the next call tries
/// again; so does the writer a reload puts in this one's place, when it
/// writes to the same file. When it writes to another, the old file stays
/// unsynced.
pub fn flush_within(limit: Duration) -> Result<()> {
    barrier_within(limit, true)
}

/// The error [`drain_within`] and [`flush_within`] return when they cannot
/// say whether the events queued before the call were written: the limit
/// passed before the writer answered, or the writer is gone and gave no
/// answer. Every error these calls produce themselves is this one; any other
/// is the writer's answer. A write the writer had failed and not yet
/// reported stays unreported, for a later call to hear. A caller that needs
/// to tell the two apart can `downcast_ref` to it.
#[derive(Debug)]
pub struct Unconfirmed(pub String);

impl std::fmt::Display for Unconfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unconfirmed {}

fn unconfirmed(what: String) -> anyhow::Error {
    anyhow::Error::new(Unconfirmed(what))
}

fn barrier_within(limit: Duration, sync: bool) -> Result<()> {
    let deadline = Instant::now() + limit;
    // A reload takes the old writer out before the new one is in, and holds
    // the events recorded meanwhile. Asking now would find no writer, or put
    // the request ahead of those events.
    let Some(_no_reload) = REINIT_LOCK.try_lock_until(deadline) else {
        return Err(unconfirmed(format!(
            "a reload of the log writer had not finished after {limit:?}"
        )));
    };
    let Some(state) = current_state() else {
        return Ok(());
    };
    if !state.policy.storage.is_enabled() {
        return Ok(());
    }
    if state.worker_dead.load(Ordering::Acquire) {
        return Err(unconfirmed("log writer worker is not running".to_string()));
    }
    let (ack_tx, ack_rx) = sync_channel(0);
    let mut request = WriterJob::Drain { ack: ack_tx, sync };
    loop {
        match state.tx.try_send(request) {
            Ok(()) => break,
            Err(TrySendError::Full(returned)) if Instant::now() < deadline => {
                request = returned;
                thread::sleep(Duration::from_millis(1));
            }
            Err(TrySendError::Full(_)) => {
                return Err(unconfirmed(format!(
                    "log writer queue was still full after {limit:?}"
                )));
            }
            Err(TrySendError::Disconnected(_)) => {
                return Err(unconfirmed(
                    "log writer worker disconnected before the drain request".to_string(),
                ));
            }
        }
    }
    match ack_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(result) => result,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(unconfirmed(format!(
            "log writer had not written its queue after {limit:?}"
        ))),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(unconfirmed(
            "log writer worker disconnected before reporting the drain result".to_string(),
        )),
    }
}

/// Resolved LLM-request-payload capture policy + the truncate cap, for the
/// turn engine's `announce_llm_request`. `None` when no writer is installed
/// (the policy defaults to `off`, so callers treat "no writer" as "off").
#[must_use]
pub fn llm_request_payload_policy() -> Option<(LlmRequestPayloadPolicy, usize)> {
    current_state().map(|s| {
        (
            s.policy.llm_request_payload,
            s.policy.tool_io_truncate_bytes,
        )
    })
}

/// Emit one event. Always fans out to the broadcast hook + tracing event.
/// If persistence is enabled, hands the serialized value to the disk
/// worker via a bounded `try_send`. The hot path performs no file I/O.
///
/// The broadcast copy carries `ephemeral_attributes` deep-merged into
/// `attributes` (live SSE consumers may render short-lived pairing
/// credentials); the persisted copy never does — `LogEvent` marks the
/// field `serde(skip)`, so the serialized value below is credential-free
/// by construction.
///
/// This is the function the `record!` macro expands into. Direct callers
/// (the schema migration tool, tests) can invoke it too, but production
/// code should go through the macro so the `tracing::event!` carries the
/// correct `file:line` source info.
pub fn record_event(event: LogEvent) {
    // `serde(skip)` on `ephemeral_attributes` keeps this value — the one
    // that reaches disk — free of broadcast-only secrets.
    let value = match serde_json::to_value(&event) {
        Ok(v) => v,
        Err(err) => {
            tracing::warn!(
                target: "zeroclaw_log_internal",
                error = ?err,
                "log: event serialization failed"
            );
            return;
        }
    };

    observer_bridge::forward(&event);
    crate::export_bridge::forward(&event);

    if let Some(hook) = current_broadcast_hook() {
        let mut broadcast_value = value.clone();
        if !event.ephemeral_attributes.is_null() {
            merge_ephemeral_into_attributes(&mut broadcast_value, &event.ephemeral_attributes);
            // Mark the frame so a broadcast consumer that cannot authenticate
            // its subscribers (an unauthenticated `/api/events` stream) fails
            // closed on the pairing secret instead of fanning it out.
            if let Value::Object(map) = &mut broadcast_value {
                map.insert(EPHEMERAL_BROADCAST_MARKER.to_string(), Value::Bool(true));
            }
        }
        let _ = hook.send(broadcast_value);
    }

    // Serialize persistence handoff with re-init. Once reload begins, events
    // are buffered until the old worker has drained and the replacement is
    // installed, so migration cannot replace a file that is still receiving
    // accepted writes.
    let mut handoff = handoff_buffer().lock();
    if let Some(buffer) = handoff.as_mut() {
        if buffer.len() < QUEUE_CAPACITY {
            buffer.push(value);
        } else {
            tracing::warn!(
                target: "zeroclaw_log_internal",
                queue_capacity = QUEUE_CAPACITY,
                "log: reload handoff buffer full; dropping event"
            );
        }
        return;
    }
    let Some(state) = current_state() else {
        return;
    };
    try_persist(&state, value);
}

fn try_persist(state: &WriterState, value: Value) {
    if !state.policy.storage.is_enabled() {
        return;
    }

    let job = WriterJob::Write(value);
    match state.tx.try_send(job) {
        Ok(()) => {}
        Err(TrySendError::Full(dropped)) => {
            let _ = dropped;
            tracing::warn!(
                target: "zeroclaw_log_internal",
                path = %state.policy.path.display(),
                queue_capacity = QUEUE_CAPACITY,
                "log: writer queue full; dropping event"
            );
        }
        Err(TrySendError::Disconnected(_)) => {
            state.worker_dead.store(true, Ordering::Release);
        }
    }
}

/// True when a broadcast frame was stamped with [`EPHEMERAL_BROADCAST_MARKER`]
/// by [`record_event`] — i.e. it carries broadcast-only pairing secrets (QR
/// payloads, pair codes) deep-merged into `attributes`.
///
/// Every consumer of the shared broadcast bus (the gateway SSE stream, the RPC
/// `logs/subscribe` forwarder) uses this to fail closed on the credential
/// unless it can prove its subscriber is authenticated.
pub fn frame_carries_ephemeral_credentials(value: &Value) -> bool {
    value
        .get(EPHEMERAL_BROADCAST_MARKER)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Strip the internal [`EPHEMERAL_BROADCAST_MARKER`] from a broadcast frame
/// before it is delivered to a consumer, so the public event shape is
/// unchanged. Returns whether the marker was present.
pub fn strip_ephemeral_broadcast_marker(value: &mut Value) -> bool {
    value
        .as_object_mut()
        .and_then(|obj| obj.remove(EPHEMERAL_BROADCAST_MARKER))
        .is_some()
}

/// Deep-merge the event's `ephemeral_attributes` into the broadcast
/// value's `attributes` object. Ephemeral keys win on conflict (they are
/// the fresher, call-site-provided data). Only object-into-object merges
/// recurse; any other shape replaces wholesale.
fn merge_ephemeral_into_attributes(broadcast_value: &mut Value, ephemeral: &Value) {
    let Some(root) = broadcast_value.as_object_mut() else {
        return;
    };
    let attributes = root
        .entry("attributes".to_string())
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    deep_merge(attributes, ephemeral);
}

fn deep_merge(target: &mut Value, incoming: &Value) {
    match (target, incoming) {
        (Value::Object(target_map), Value::Object(incoming_map)) => {
            for (key, incoming_child) in incoming_map {
                match target_map.get_mut(key) {
                    Some(target_child) => deep_merge(target_child, incoming_child),
                    None => {
                        target_map.insert(key.clone(), incoming_child.clone());
                    }
                }
            }
        }
        (target_slot, incoming_value) => {
            *target_slot = incoming_value.clone();
        }
    }
}

/// Serialize one event as a single JSONL line (terminated with `\n`) to the
/// provided buffered writer. Pure helper: does not open, flush, or fsync the
/// file — the caller owns the [`BufWriter`] lifecycle.
///
/// Used by the production append path (`append_line`). The rolling trim path
/// (`trim_to_last_entries`) writes the original JSONL bytes from the
/// line-buffered reader directly, so it stays inline rather than going
/// through this helper (re-serializing would risk non-byte-identical output
/// for non-canonical input, e.g. reordered keys or whitespace).
fn write_jsonl_line<W: Write + ?Sized>(writer: &mut W, value: &Value) -> Result<()> {
    serde_json::to_writer(&mut *writer, value).context("serializing log line")?;
    writer.write_all(b"\n").context("writing newline")?;
    Ok(())
}

/// Rows a `Rolling` file may hold before it is trimmed back to `max_entries`.
fn rolling_trim_threshold(max_entries: usize) -> u64 {
    max_entries.saturating_add(max_entries / ROLLING_TRIM_SLACK_DIVISOR) as u64
}

/// Rolling retention for the row `write_one` has just appended.
///
/// Keeping only the newest `max_entries` rows means rewriting the file:
/// nothing drops rows from the front of a file in place. Doing that after
/// every append past the cap made each event cost a read and a copy of the
/// whole window. So the file is allowed to run past the cap by a quarter
/// (`ROLLING_TRIM_SLACK_DIVISOR`) and is then cut back to exactly
/// `max_entries`: one rewrite for every `max_entries / 4 + 1` appends. While
/// this worker is the only writer and its trims succeed, the newest
/// `max_entries` rows are on disk throughout, with up to a quarter as many
/// older rows ahead of them until the next trim. A cap under four has no
/// slack and still trims on every append past it.
///
/// The row count is this worker's own. It is read from the file, already
/// holding the new row, by the first append after the worker starts, after
/// each trim and after a failed write, and counted up per append in between.
/// A row another process appends in that stretch is not in it, so the file
/// can pass the threshold by that much until a worker next reads it. A file
/// that a writer with no trim of its own keeps appending to is therefore cut
/// back only as often as this worker's own appends pass the threshold.
fn trim_rolling_window(state: &Arc<WorkerState>) -> Result<()> {
    let rows = match state.rolling_rows.load(Ordering::Relaxed) {
        // The file already holds the row just appended.
        ROLLING_ROWS_UNKNOWN => count_nonempty_lines(&state.policy.path)? as u64,
        known => known.saturating_add(1),
    };
    if rows <= rolling_trim_threshold(state.policy.max_entries) {
        state.rolling_rows.store(rows, Ordering::Relaxed);
        return Ok(());
    }
    // The trim replaces the file, and may fail partway. Either way the next
    // append reads what is on disk rather than a count from before it.
    state
        .rolling_rows
        .store(ROLLING_ROWS_UNKNOWN, Ordering::Relaxed);
    trim_to_last_entries(state)
}

/// Rolling trim. Streams the file line-by-line into a temp file, keeping
/// the last `max_entries` lines, then atomically renames. Never loads the
/// whole file into memory.
fn trim_to_last_entries(state: &Arc<WorkerState>) -> Result<()> {
    // Count lines first (cheap pass).
    let total = count_nonempty_lines(&state.policy.path)?;
    if total <= state.policy.max_entries {
        return Ok(());
    }
    let skip = total - state.policy.max_entries;

    let tmp = state.policy.path.with_extension(format!(
        "tmp.{}.{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
    ));

    // The guard lives outside the inner block and the file is moved into the
    // `BufWriter` inside it, so the handle is closed before the guard can
    // remove the temp file.
    let (out_file, mut temp_cleanup) = create_exclusive_temp(&tmp, "trim")?;
    {
        let mut out = BufWriter::new(out_file);

        let in_file = fs::File::open(&state.policy.path)
            .with_context(|| format!("opening log for trim: {}", state.policy.path.display()))?;
        let mut reader = BufReader::new(in_file);
        let mut line = Vec::new();
        let mut index = 0;
        loop {
            line.clear();
            if reader
                .read_until(b'\n', &mut line)
                .context("reading log line during trim")?
                == 0
            {
                break;
            }
            if !is_blank_log_line(&line) {
                if index >= skip {
                    out.write_all(&line).context("writing trim line")?;
                }
                index += 1;
            }
        }
        out.flush().context("flushing trim file")?;
        out.into_inner()
            .context("taking trim file out of buf writer")?
            .sync_data()
            .context("fsync trim file")?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    before_trim_rename_hook()?;
    fs::rename(&tmp, &state.policy.path).with_context(|| {
        format!(
            "renaming trim temp {} → {}",
            tmp.display(),
            state.policy.path.display()
        )
    })?;
    temp_cleanup.disarm();

    Ok(())
}

// Test seam: fails the trim after the temp file is fully written and before
// the rename, the window in which every earlier error path leaked the file.
// Thread-local, so a test must call `trim_to_last_entries` from its own
// thread rather than through the worker.
#[cfg(test)]
thread_local! {
    static FAIL_BEFORE_TRIM_RENAME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn before_trim_rename_hook() -> Result<()> {
    if FAIL_BEFORE_TRIM_RENAME.with(std::cell::Cell::get) {
        anyhow::bail!("injected failure before trim rename");
    }
    Ok(())
}

#[cfg(not(test))]
fn before_trim_rename_hook() -> Result<()> {
    Ok(())
}

/// Treat undecodable rows as nonblank so they age out with the retained window.
fn is_blank_log_line(line: &[u8]) -> bool {
    std::str::from_utf8(line).is_ok_and(|text| text.trim().is_empty())
}

fn count_nonempty_lines(path: &Path) -> Result<usize> {
    let file = fs::File::open(path)
        .with_context(|| format!("opening log to count lines: {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut count = 0;
    loop {
        line.clear();
        if reader
            .read_until(b'\n', &mut line)
            .context("reading log line for count")?
            == 0
        {
            return Ok(count);
        }
        if !is_blank_log_line(&line) {
            count += 1;
        }
    }
}

/// Seed the in-memory line counter at worker startup. A missing active file
/// is the normal state for a fresh workspace and returns `0` silently.
/// Any other I/O error is logged at `warn` level and also returns `0` so the
/// worker can start rather than panicking; it will self-correct once enough
/// events are written to trigger an entry-count rotation.
fn seed_line_count(path: &Path) -> u64 {
    match count_nonempty_lines(path) {
        Ok(n) => n as u64,
        Err(ref err)
            if err
                .root_cause()
                .downcast_ref::<std::io::Error>()
                .map(|e| e.kind() == std::io::ErrorKind::NotFound)
                .unwrap_or(false) =>
        {
            0
        }
        Err(err) => {
            tracing::warn!(
                target: "zeroclaw_log",
                error = ?err,
                "log: could not seed entry-count from active file; starting from 0"
            );
            0
        }
    }
}

/// Rotate the active file to an archive when it has crossed a UTC day boundary
/// since its last write. No-op when daily rotation is off, the file is absent,
/// or it was last written today. Returns `true` when a rotation occurred.
fn maybe_rotate_for_date(state: &Arc<WorkerState>) -> Result<bool> {
    if !state.policy.rotate_daily {
        return Ok(false);
    }
    let path = &state.policy.path;
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("stat log for date rotation: {}", path.display()));
        }
    };
    // An empty active file has nothing worth archiving.
    if meta.len() == 0 {
        return Ok(false);
    }
    let modified: DateTime<Utc> = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH).into();
    if modified.date_naive() < Utc::now().date_naive() {
        rotate_active(state, modified)?;
        return Ok(true);
    }
    Ok(false)
}

/// Rotate the active file when a just-completed append left it at or above the
/// configured byte budget. No-op when size rotation is disabled (`max_bytes`
/// `== 0`) or the file is under budget. Returns `true` when a rotation occurred.
fn maybe_rotate_for_size(state: &Arc<WorkerState>) -> Result<bool> {
    let max = state.policy.max_bytes;
    if max == 0 {
        return Ok(false);
    }
    let path = &state.policy.path;
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("stat log for size rotation: {}", path.display()));
        }
    };
    if meta.len() >= max {
        // Stamp the archive with the file's last-write time (its newest event),
        // matching date rotation, so the archive name reflects its contents.
        let when: DateTime<Utc> = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH).into();
        rotate_active(state, when)?;
        return Ok(true);
    }
    Ok(false)
}

/// Rotate the active file when the in-memory line counter says the segment has
/// reached the configured entry cap. Returns `true` when a rotation occurred.
fn maybe_rotate_for_entry_count(state: &Arc<WorkerState>) -> Result<bool> {
    let cap = state.policy.max_entries_per_segment;
    if cap == 0 {
        return Ok(false);
    }
    let count = state.line_count.load(Ordering::Relaxed);
    if count < cap as u64 {
        return Ok(false);
    }
    let path = &state.policy.path;
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("stat log for entry-count rotation: {}", path.display()));
        }
    };
    if meta.len() == 0 {
        return Ok(false);
    }
    let when: DateTime<Utc> = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH).into();
    rotate_active(state, when)?;
    Ok(true)
}

fn rotate_active(state: &Arc<WorkerState>, when: DateTime<Utc>) -> Result<()> {
    // The sequence is only seeded from disk when the policy owns archives, so a
    // rotation under any other policy would stamp a meaningless number and add
    // an archive to a series that nothing reads. Refuse before touching the
    // log: a debug assertion is compiled out of release builds, where the
    // rotation would go ahead.
    if !state.policy.storage.reads_archives() {
        anyhow::bail!("rotate_active reached under a policy that does not own archives");
    }
    let path = &state.policy.path;
    // Claim the next number before renaming so the archive name records where
    // this segment falls in the series.
    let seq = state.next_archive_seq.fetch_add(1, Ordering::Relaxed);
    let archive = archive_path(path, when, seq)?;
    fs::rename(path, &archive)
        .with_context(|| format!("rotating log {} → {}", path.display(), archive.display()))?;

    // Record the number before retention runs: retention may delete this very
    // archive, and the series must not fall back to it on the next restart.
    record_seq_watermark(path, seq);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&archive, fs::Permissions::from_mode(0o600));
    }

    run_retention(&state.policy);
    Ok(())
}

/// Path of the sidecar that records the highest archive sequence ever issued.
///
/// Sits next to the active log as `<basename>.seq`, which does not match the
/// archive-name shape, so `list_archives` never mistakes it for a segment.
fn seq_watermark_path(active: &Path) -> PathBuf {
    let dir = active.parent().unwrap_or_else(|| Path::new("."));
    let name = active
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("runtime-trace");
    dir.join(format!("{name}.seq"))
}

/// Record `seq` as the highest number ever issued, if it beats what is stored.
///
/// Best-effort: a failure here costs monotonicity across a wipe-and-restart,
/// which the reader already handles as an unresolvable cursor, so it must never
/// fail the append that triggered the rotation.
fn record_seq_watermark(active: &Path, seq: u64) {
    let path = seq_watermark_path(active);
    let stored = read_seq_watermark(active);
    if stored >= seq {
        return;
    }
    if let Err(err) = fs::write(&path, seq.to_string()) {
        tracing::warn!(
            target: "zeroclaw_log_internal",
            error = ?err,
            path = %path.display(),
            "log: could not record the rotation sequence high-water mark; a later \
             restart may reuse a number if retention removes every archive",
        );
    }
}

/// Highest sequence recorded by a previous run, or `0` when there is none.
fn read_seq_watermark(active: &Path) -> u64 {
    fs::read_to_string(seq_watermark_path(active))
        .ok()
        .and_then(|raw| raw.trim().parse().ok())
        .unwrap_or(0)
}

/// The value `WorkerState::next_archive_seq` starts from.
///
/// Only a policy that owns archives reads the disk. Listing the log directory
/// costs time proportional to its entry count and runs while the daemon holds
/// config ownership, so the other policies skip it: they never create archives
/// and never read this number. `1` is what `seed_archive_seq` returns for a
/// directory with no archives and no sidecar.
fn initial_archive_seq(policy: &ResolvedPolicy) -> u64 {
    if policy.storage.reads_archives() {
        seed_archive_seq(&policy.path)
    } else {
        1
    }
}

/// The next archive sequence number to issue.
///
/// Taken from two sources, whichever is higher: the numbered archives still on
/// disk, and a small sidecar recording the highest number ever issued. The
/// archives alone are not enough. Age-based retention can delete every numbered
/// archive, and a restart would then begin again at 1 while a client still
/// holds a cursor naming sequence 1. That cursor is supposed to be
/// unresolvable, but it would instead bind to an unrelated future archive and
/// show the client history it never asked for. The sidecar keeps the series
/// monotonic across that wipe.
///
/// Legacy archives written before numbering existed contribute nothing here.
/// They sort before every numbered archive, so starting a fresh series at 1
/// alongside them is correct.
fn seed_archive_seq(active: &Path) -> u64 {
    let on_disk = match list_archives(active) {
        Ok(archives) => archives
            .iter()
            .filter_map(|(_, order)| match order {
                ArchiveOrder::Seq(n) => Some(*n),
                ArchiveOrder::Legacy(_) => None,
            })
            .max()
            .unwrap_or(0),
        Err(err) => {
            // A directory that cannot be listed is reported by the query path
            // as well. The watermark below still bounds the series, so this
            // only loses the archives-on-disk half of the comparison.
            tracing::warn!(
                target: "zeroclaw_log",
                error = ?err,
                path = %active.display(),
                "log: could not read existing archives to seed the rotation sequence",
            );
            0
        }
    };
    on_disk.max(read_seq_watermark(active)).saturating_add(1)
}

/// Build the archive path for `path`, stamping the timestamp before the
/// extension and disambiguating same-second rotations with a numeric suffix.
fn archive_path(path: &Path, when: DateTime<Utc>, seq: u64) -> Result<PathBuf> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .context("log path has no file name")?;
    let (base, ext) = split_base_ext(file_name);
    let stamp = when.format("%Y%m%d-%H%M%S").to_string();

    // The sequence number leads so the name itself carries segment order: a
    // reader sorts by it and never has to infer order from mtimes, which are
    // an observation made at enumeration time and can misorder segments when
    // several rotations land during one read. The stamp stays for operators
    // reading the directory.
    //
    // The existence check and the subsequent `fs::rename` both run on the
    // single-threaded worker, so this check-then-rename has no in-process
    // race. A collision here means the seeded series overlapped something on
    // disk; bumping the sequence keeps names unique and order intact.
    let mut seq = seq;
    let width = SEQ_WIDTH;
    let mut candidate = dir.join(format!("{base}.{seq:0width$}-{stamp}{ext}"));
    while candidate.exists() {
        seq = seq.saturating_add(1);
        candidate = dir.join(format!("{base}.{seq:0width$}-{stamp}{ext}"));
    }
    Ok(candidate)
}

/// Split a log file name into `(base, ext)` where `ext` includes the leading
/// dot (or is empty). The split is on the *last* dot so multi-dot names keep
/// only their final extension: `runtime-trace.jsonl` → `("runtime-trace",
/// ".jsonl")`; `a.b.jsonl` → `("a.b", ".jsonl")`; `trace` → `("trace", "")`.
/// Prune rotated archives by age then by count. Best-effort: a removal failure
/// is logged but never fails the enclosing append, since retention is
/// housekeeping rather than part of the durability contract.
fn run_retention(policy: &ResolvedPolicy) {
    let max_files = policy.retention_max_files;
    let max_age_days = policy.retention_max_age_days;
    if max_files == 0 && max_age_days == 0 {
        return;
    }

    let mut archives = match list_archives(&policy.path) {
        Ok(a) => a,
        Err(err) => {
            tracing::warn!(
                target: "zeroclaw_log_internal",
                error = ?err,
                "log: listing archives for retention failed",
            );
            return;
        }
    };
    // Newest first, so a later count cap keeps the most recent archives. The
    // ordering key comes from the archive name where available, so it stays
    // correct even if a file's mtime was touched after it was written.
    archives.sort_by_key(|(_, order)| std::cmp::Reverse(*order));

    // Age-based cleanup. This one genuinely needs wall-clock age, so it reads
    // mtime from the filesystem rather than the name-derived ordering key. An
    // archive whose mtime cannot be read is kept: deleting a file we failed to
    // measure would be the more destructive choice.
    if max_age_days > 0
        && let Some(cutoff) =
            SystemTime::now().checked_sub(Duration::from_secs(max_age_days.saturating_mul(86_400)))
    {
        archives.retain(|(p, _)| {
            let Ok(mtime) = fs::metadata(p).and_then(|m| m.modified()) else {
                return true;
            };
            if mtime < cutoff {
                remove_archive(p);
                false
            } else {
                true
            }
        });
    }

    // Count-based cleanup: keep the newest `max_files`, drop the rest.
    if max_files > 0 && archives.len() > max_files {
        for (p, _) in archives.iter().skip(max_files) {
            remove_archive(p);
        }
    }
}

fn remove_archive(path: &Path) {
    if let Err(err) = fs::remove_file(path) {
        tracing::warn!(
            target: "zeroclaw_log_internal",
            error = ?err,
            path = %path.display(),
            "log: pruning rotated archive failed",
        );
    }
}

pub(crate) static WRITER_TEST_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{EventCategory, Severity};
    // Archive-name predicates live in `reader`; only the tests below exercise
    // them directly, so importing them at module scope would be unused in a
    // non-test build.
    use crate::reader::{is_archive_core, is_stamp};

    fn install_writer(dir: &Path, max_entries: usize) {
        let cfg = LogConfig {
            log_persistence: "rolling".into(),
            log_persistence_max_entries: max_entries,
            ..LogConfig::default()
        };
        // The writer this replaces exits first, so that nothing it leaves
        // is added after the ledger is cleared, and the new one starts
        // after, so that nothing of its own is cleared.
        shutdown_current_writer(SHUTDOWN_WARN_AFTER);
        process_unsettled().clear();
        init_from_config(&cfg, dir);
    }

    fn detached_enabled_policy(dir: &Path) -> ResolvedPolicy {
        install_writer(dir, 10);
        let policy = current_state().unwrap().policy.clone();
        shutdown_current_writer(SHUTDOWN_WARN_AFTER);
        policy
    }

    fn install_test_state(
        policy: ResolvedPolicy,
        tx: SyncSender<WriterJob>,
        worker_dead: WorkerDead,
    ) {
        *slot().write() = Some(Arc::new(WriterState {
            policy,
            tx,
            worker_dead,
        }));
    }

    #[test]
    fn flush_without_writer_is_noop() {
        let _guard = WRITER_TEST_LOCK.lock();
        shutdown_current_writer(SHUTDOWN_WARN_AFTER);

        flush_for_test().unwrap();
    }

    /// `runtime_trace_path` reports the configured path whatever the storage
    /// mode; `active_log_path` reports only what the installed writer actually
    /// persists to. The gateway's `/api/logs` response gates
    /// `persistence_enabled` on this, so reading the configured path there let
    /// a daemon with persistence disabled advertise it as enabled and serve
    /// whatever stale file sat at the configured path.
    #[test]
    fn active_log_path_is_none_while_the_configured_path_survives() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = LogConfig {
            log_persistence: "none".into(),
            ..LogConfig::default()
        };
        init_from_config(&cfg, tmp.path());

        assert!(
            runtime_trace_path().is_some(),
            "the configured path is still reported, which is exactly why it cannot gate persistence"
        );
        assert!(
            active_log_path().is_none(),
            "a writer that persists nothing must not report an active log path"
        );

        shutdown_current_writer(SHUTDOWN_WARN_AFTER);
    }

    #[test]
    fn flush_with_disabled_storage_is_noop() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = LogConfig {
            log_persistence: "none".into(),
            ..LogConfig::default()
        };
        init_from_config(&cfg, tmp.path());

        flush_for_test().unwrap();
    }

    #[test]
    fn flush_before_first_write_creates_empty_active_file() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        install_writer(tmp.path(), 10);

        flush_for_test().unwrap();

        let path = runtime_trace_path().unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "");
    }

    #[test]
    fn flush_reports_active_file_open_failure() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        install_writer(tmp.path(), 10);

        let path = runtime_trace_path().unwrap();
        fs::create_dir_all(&path).unwrap();

        let err = flush_for_test().unwrap_err();
        assert!(
            format!("{err:#}").contains("opening log file"),
            "flush should report the active-file open failure: {err:#}"
        );
    }

    #[test]
    fn flush_reports_dead_worker() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let policy = detached_enabled_policy(tmp.path());
        let (tx, rx) = sync_channel(1);
        drop(rx);
        install_test_state(policy, tx, Arc::new(AtomicBool::new(true)));

        let err = flush_for_test().unwrap_err();
        slot().write().take();
        assert_eq!(err.to_string(), "log writer worker is not running");
    }

    #[test]
    fn flush_reports_request_channel_disconnect() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let policy = detached_enabled_policy(tmp.path());
        let (tx, rx) = sync_channel(1);
        drop(rx);
        install_test_state(policy, tx, Arc::new(AtomicBool::new(false)));

        let err = flush_for_test().unwrap_err();
        slot().write().take();
        assert_eq!(
            err.to_string(),
            "log writer worker disconnected before flush request"
        );
    }

    #[test]
    fn flush_reports_result_channel_disconnect() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let policy = detached_enabled_policy(tmp.path());
        let (tx, rx) = sync_channel(1);
        install_test_state(policy, tx, Arc::new(AtomicBool::new(false)));
        let worker = thread::spawn(move || match rx.recv().unwrap() {
            WriterJob::Flush(ack) => drop(ack),
            _ => panic!("expected flush job"),
        });

        let err = flush_for_test().unwrap_err();
        worker.join().unwrap();
        slot().write().take();
        assert_eq!(
            err.to_string(),
            "log writer worker disconnected before reporting flush result"
        );
    }

    /// Holds the installed writer's worker inside a job until the returned
    /// sender is used, so that whatever is recorded meanwhile stays queued.
    fn hold_the_worker() -> SyncSender<()> {
        let (entered_tx, entered_rx) = sync_channel(0);
        let (release_tx, release_rx) = sync_channel(0);
        current_state()
            .unwrap()
            .tx
            .send(WriterJob::Pause {
                entered: entered_tx,
                release: release_rx,
            })
            .unwrap();
        entered_rx.recv().unwrap();
        release_tx
    }

    #[test]
    fn flush_within_without_writer_is_noop() {
        let _guard = WRITER_TEST_LOCK.lock();
        shutdown_current_writer(SHUTDOWN_WARN_AFTER);

        flush_within(Duration::from_secs(1)).unwrap();
    }

    #[test]
    fn flush_within_writes_what_is_still_queued() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        install_writer(tmp.path(), 100);
        let path = current_state().unwrap().policy.path.clone();

        let release = hold_the_worker();
        for i in 0..5 {
            let mut ev = LogEvent::new(Severity::Info, "test", EventCategory::Agent);
            ev.message = Some(format!("queued-{i}"));
            record_event(ev);
        }
        // What a process that exited now would lose.
        assert!(
            !path.exists() || !logged_messages(&path).iter().any(|m| m == "queued-0"),
            "the events should still be queued, not written"
        );

        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            release.send(()).unwrap();
        });
        flush_within(Duration::from_secs(60)).unwrap();
        releaser.join().unwrap();

        let written = logged_messages(&path);
        for i in 0..5 {
            let message = format!("queued-{i}");
            assert!(written.contains(&message), "{message} was not written");
        }
        shutdown_current_writer(SHUTDOWN_WARN_AFTER);
    }

    #[test]
    fn flush_within_gives_up_when_the_worker_does_not_finish() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        install_writer(tmp.path(), 100);
        let release = hold_the_worker();

        let limit = Duration::from_millis(150);
        let started = Instant::now();
        let err = flush_within(limit).unwrap_err();
        assert!(err.downcast_ref::<Unconfirmed>().is_some(), "{err:#}");
        assert!(started.elapsed() >= limit, "gave up before the limit");
        assert_eq!(
            err.to_string(),
            format!("log writer had not written its queue after {limit:?}")
        );

        // The abandoned request does not get in the way of a later one.
        release.send(()).unwrap();
        flush_within(Duration::from_secs(60)).unwrap();
        shutdown_current_writer(SHUTDOWN_WARN_AFTER);
    }

    #[test]
    fn flush_within_gives_up_on_a_queue_that_stays_full() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let policy = detached_enabled_policy(tmp.path());
        let (tx, rx) = sync_channel(1);
        // One job fills the queue, and nothing takes it.
        tx.send(WriterJob::Write(Value::Null)).unwrap();
        install_test_state(policy, tx, Arc::new(AtomicBool::new(false)));

        let limit = Duration::from_millis(150);
        let started = Instant::now();
        let err = flush_within(limit).unwrap_err();
        assert!(err.downcast_ref::<Unconfirmed>().is_some(), "{err:#}");
        assert!(started.elapsed() >= limit, "gave up before the limit");
        assert_eq!(
            err.to_string(),
            format!("log writer queue was still full after {limit:?}")
        );
        slot().write().take();
        drop(rx);
    }

    #[test]
    fn drain_syncs_only_when_asked_and_only_when_something_was_written() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let state = trim_state(tmp.path(), 100);
        let path = state.policy.path.clone();
        // Every sync counted below is one a drain made.
        state.no_periodic_sync.store(true, Ordering::Release);
        // Start from no file at all: a sync would create one.
        let _ = fs::remove_file(&path);
        let (tx, worker, drain) = draining_worker(&state);
        let drain_without_sync = || -> Result<()> {
            let (ack_tx, ack_rx) = sync_channel(0);
            tx.send(WriterJob::Drain {
                ack: ack_tx,
                sync: false,
            })
            .unwrap();
            ack_rx.recv().unwrap()
        };
        let syncs = || state.sync_attempts.load(Ordering::Acquire);

        drain().unwrap();
        assert!(
            !path.exists(),
            "a drain with nothing written touched the log"
        );
        assert_eq!(syncs(), 0);

        // Asked only to get the row written: it is in the file, unsynced.
        tx.send(write_job("written")).unwrap();
        drain_without_sync().unwrap();
        assert_eq!(logged_messages(&path), vec!["written".to_string()]);
        assert_eq!(syncs(), 0);

        // Asked to sync as well: once, and not again with nothing new.
        drain().unwrap();
        assert_eq!(syncs(), 1);
        drain().unwrap();
        assert_eq!(syncs(), 1);

        drop(drain);
        drop(tx);
        worker.join().unwrap();
    }

    /// Runs the worker loop on a channel of the test's own. The closure asks
    /// it to drain and returns its answer.
    fn draining_worker(
        state: &Arc<WorkerState>,
    ) -> (
        SyncSender<WriterJob>,
        thread::JoinHandle<()>,
        impl Fn() -> Result<()>,
    ) {
        let (tx, rx) = sync_channel::<WriterJob>(4);
        let worker = {
            let state = Arc::clone(state);
            thread::spawn(move || worker_main(rx, state))
        };
        let drain = {
            let tx = tx.clone();
            move || -> Result<()> {
                let (ack_tx, ack_rx) = sync_channel(0);
                tx.send(WriterJob::Drain {
                    ack: ack_tx,
                    sync: true,
                })
                .unwrap();
                ack_rx.recv().unwrap()
            }
        };
        (tx, worker, drain)
    }

    fn write_job(msg: &str) -> WriterJob {
        let mut ev = LogEvent::new(Severity::Info, "test", EventCategory::Agent);
        ev.message = Some(msg.to_string());
        WriterJob::Write(serde_json::to_value(&ev).unwrap())
    }

    #[test]
    fn drain_reports_a_write_that_failed_to_the_caller_that_hears_it() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let state = trim_state(tmp.path(), 100);
        let path = state.policy.path.clone();
        let (tx, worker, drain) = draining_worker(&state);

        // A directory where the log should be: the write cannot open it.
        let _ = fs::remove_file(&path);
        fs::create_dir(&path).unwrap();
        tx.send(write_job("unwritable")).unwrap();

        // A requester that gave up before the answer came does not use the
        // report up: the next one still hears it.
        let (abandoned_tx, abandoned_rx) = sync_channel(0);
        drop(abandoned_rx);
        tx.send(WriterJob::Drain {
            ack: abandoned_tx,
            sync: false,
        })
        .unwrap();
        let err = drain().unwrap_err().to_string();
        // The count, and the cause with the file it was about.
        assert!(
            err.starts_with("1 write(s) to the log failed; the last error was: opening log file"),
            "{err}"
        );
        assert!(err.contains(&path.display().to_string()), "{err}");

        // Reported once: with nothing new since, the next answer is clean.
        fs::remove_dir(&path).unwrap();
        drain().unwrap();

        drop(drain);
        drop(tx);
        worker.join().unwrap();
    }

    #[test]
    fn a_write_that_failed_under_one_writer_is_reported_by_the_next() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let first = trim_state(tmp.path(), 100);
        let path = first.policy.path.clone();

        // The first writer fails a write and is replaced before anyone asks.
        let _ = fs::remove_file(&path);
        fs::create_dir(&path).unwrap();
        {
            let (tx, worker, drain) = draining_worker(&first);
            tx.send(write_job("unwritable")).unwrap();
            drop(drain);
            drop(tx);
            worker.join().unwrap();
        }
        fs::remove_dir(&path).unwrap();

        // Its replacement shares the ledger, as two installed writers do.
        let mut second = trim_state(tmp.path(), 100);
        Arc::get_mut(&mut second).unwrap().unsettled = Arc::clone(&first.unsettled);
        let (tx, worker, drain) = draining_worker(&second);
        let err = drain().unwrap_err().to_string();
        assert!(err.starts_with("1 write(s) to the log failed"), "{err}");
        drain().unwrap();

        drop(drain);
        drop(tx);
        worker.join().unwrap();
    }

    #[test]
    fn a_failed_sync_leaves_the_write_unsynced_for_the_next_drain() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let state = trim_state(tmp.path(), 100);
        state.no_periodic_sync.store(true, Ordering::Release);
        let (tx, worker, drain) = draining_worker(&state);
        let syncs = || state.sync_attempts.load(Ordering::Acquire);

        tx.send(write_job("written")).unwrap();
        state.fail_syncs.store(true, Ordering::Release);
        let err = drain().unwrap_err().to_string();
        assert_eq!(err, "injected sync failure");
        assert_eq!(syncs(), 1);
        // Still unsynced, so the next drain tries again rather than
        // answering that there is nothing to do.
        assert!(drain().is_err());
        assert_eq!(syncs(), 2);

        state.fail_syncs.store(false, Ordering::Release);
        drain().unwrap();
        assert_eq!(syncs(), 3);
        drain().unwrap();
        assert_eq!(syncs(), 3);

        drop(drain);
        drop(tx);
        worker.join().unwrap();
    }

    #[test]
    fn a_file_one_writer_left_unsynced_is_synced_by_the_next() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let first = trim_state(tmp.path(), 100);
        first.no_periodic_sync.store(true, Ordering::Release);

        // The first writer exits with a row its final sync did not cover.
        {
            let (tx, worker, drain) = draining_worker(&first);
            tx.send(write_job("written")).unwrap();
            first.fail_syncs.store(true, Ordering::Release);
            drop(drain);
            drop(tx);
            worker.join().unwrap();
        }
        assert_eq!(
            first.unsettled.unsynced_at_exit.lock().clone(),
            vec![first.policy.path.clone()]
        );

        // Its replacement, on the same file, has written nothing itself and
        // still has a sync to make.
        let mut second = trim_state(tmp.path(), 100);
        assert_eq!(second.policy.path, first.policy.path);
        Arc::get_mut(&mut second).unwrap().unsettled = Arc::clone(&first.unsettled);
        second.no_periodic_sync.store(true, Ordering::Release);
        let (tx, worker, drain) = draining_worker(&second);
        drain().unwrap();
        assert_eq!(second.sync_attempts.load(Ordering::Acquire), 1);
        assert!(second.unsettled.unsynced_at_exit.lock().is_empty());
        drain().unwrap();
        assert_eq!(second.sync_attempts.load(Ordering::Acquire), 1);

        drop(drain);
        drop(tx);
        worker.join().unwrap();
    }

    #[test]
    fn each_file_left_unsynced_waits_for_a_writer_of_its_own() {
        let _guard = WRITER_TEST_LOCK.lock();
        let here = tempfile::tempdir().unwrap();
        let there = tempfile::tempdir().unwrap();
        let ledger: Arc<Unsettled> = Arc::default();
        // A writer on a file, sharing `ledger`, with only the syncs a test
        // asks for.
        let writer_on = |dir: &Path| {
            let mut state = trim_state(dir, 100);
            Arc::get_mut(&mut state).unwrap().unsettled = Arc::clone(&ledger);
            state.no_periodic_sync.store(true, Ordering::Release);
            state
        };
        // Writes one row and exits with a final sync that fails.
        let leave_unsynced = |state: &Arc<WorkerState>| {
            let (tx, worker, drain) = draining_worker(state);
            tx.send(write_job("written")).unwrap();
            state.fail_syncs.store(true, Ordering::Release);
            drop(drain);
            drop(tx);
            worker.join().unwrap();
        };

        // First one file is left unsynced, then another.
        let first_here = writer_on(here.path());
        leave_unsynced(&first_here);
        let first_there = writer_on(there.path());
        assert_ne!(first_here.policy.path, first_there.policy.path);
        leave_unsynced(&first_there);
        assert_eq!(ledger.unsynced_at_exit.lock().len(), 2);

        // A writer back on the first file still has its sync to make, and
        // leaves the other file's note alone.
        let back_here = writer_on(here.path());
        let (tx, worker, drain) = draining_worker(&back_here);
        drain().unwrap();
        assert_eq!(back_here.sync_attempts.load(Ordering::Acquire), 1);
        assert_eq!(
            ledger.unsynced_at_exit.lock().clone(),
            vec![first_there.policy.path.clone()]
        );
        drop(drain);
        drop(tx);
        worker.join().unwrap();
    }

    #[test]
    fn a_writer_of_another_file_does_not_take_over_the_sync() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let state = trim_state(tmp.path(), 100);
        state.no_periodic_sync.store(true, Ordering::Release);
        // A writer of some other file exited with it unsynced.
        let elsewhere = other.path().join("elsewhere.jsonl");
        state
            .unsettled
            .unsynced_at_exit
            .lock()
            .push(elsewhere.clone());

        let (tx, worker, drain) = draining_worker(&state);
        drain().unwrap();
        // This writer has nothing of its own to sync and does not touch the
        // other file. The note stays for a writer of that file.
        assert_eq!(state.sync_attempts.load(Ordering::Acquire), 0);
        assert!(!elsewhere.exists());
        assert_eq!(
            state.unsettled.unsynced_at_exit.lock().clone(),
            vec![elsewhere]
        );

        drop(drain);
        drop(tx);
        worker.join().unwrap();
    }

    #[test]
    fn a_writer_that_is_gone_leaves_the_caller_unconfirmed() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let policy = detached_enabled_policy(tmp.path());

        // The worker thread has stopped: nothing will answer.
        let (tx, rx) = sync_channel::<WriterJob>(1);
        install_test_state(policy.clone(), tx, Arc::new(AtomicBool::new(true)));
        let err = drain_within(Duration::from_secs(60)).unwrap_err();
        assert_eq!(err.to_string(), "log writer worker is not running");
        assert!(err.downcast_ref::<Unconfirmed>().is_some());
        drop(rx);

        // The worker takes the request and goes away without answering.
        let (tx, rx) = sync_channel::<WriterJob>(1);
        install_test_state(policy, tx, Arc::new(AtomicBool::new(false)));
        let gone = thread::spawn(move || drop(rx.recv()));
        let err = flush_within(Duration::from_secs(60)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "log writer worker disconnected before reporting the drain result"
        );
        assert!(err.downcast_ref::<Unconfirmed>().is_some());
        gone.join().unwrap();
        slot().write().take();
    }

    #[test]
    fn flush_within_waits_for_a_reload_and_gives_up_at_the_limit() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        install_writer(tmp.path(), 100);

        // What a reload holds for as long as it runs.
        let reload = REINIT_LOCK.lock();
        let limit = Duration::from_millis(150);
        let started = Instant::now();
        let err = flush_within(limit).unwrap_err();
        assert!(err.downcast_ref::<Unconfirmed>().is_some(), "{err:#}");
        assert!(started.elapsed() >= limit, "gave up before the limit");
        assert_eq!(
            err.to_string(),
            format!("a reload of the log writer had not finished after {limit:?}")
        );

        drop(reload);
        flush_within(Duration::from_secs(60)).unwrap();
        shutdown_current_writer(SHUTDOWN_WARN_AFTER);
    }

    #[test]
    fn append_and_rolling_keeps_only_max_entries() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        install_writer(tmp.path(), 3);

        for i in 0..10 {
            let mut ev = LogEvent::new(Severity::Info, "test", EventCategory::Agent);
            ev.message = Some(format!("event-{i}"));
            record_event(ev);
        }

        flush_for_test().unwrap();
        let path = runtime_trace_path().unwrap();
        let contents = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = contents.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(lines.len(), 3);
        // Last three should be 7, 8, 9 (oldest to newest order preserved).
        for (idx, &line) in lines.iter().enumerate() {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(v["message"].as_str().unwrap(), format!("event-{}", idx + 7));
        }
    }

    #[test]
    fn rolling_trim_keeps_working_with_a_damaged_line() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = LogConfig {
            log_persistence: "rolling".into(),
            log_persistence_max_entries: 3,
            ..LogConfig::default()
        };
        let path = ResolvedPolicy::from_config(&cfg, tmp.path()).path;
        let seeded = LogEvent::new(Severity::Info, "test", EventCategory::Agent);
        let mut good_line = serde_json::to_vec(&seeded).unwrap();
        good_line.extend(b"\r\n");
        let damaged_line = b"\xff\n";
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            [
                b"{\"old\":true}\n".as_slice(),
                &good_line,
                damaged_line,
                "\u{2003}\r\n".as_bytes(),
            ]
            .concat(),
        )
        .unwrap();

        init_from_config(&cfg, tmp.path());
        emit("one");
        let trace = fs::read(&path).unwrap();
        let mut lines = trace.split_inclusive(|byte| *byte == b'\n');
        assert_eq!(lines.next(), Some(good_line.as_slice()));
        assert_eq!(lines.next(), Some(damaged_line.as_slice()));
        let newest: LogEvent = serde_json::from_slice(lines.next().unwrap()).unwrap();
        assert_eq!(newest.message.as_deref(), Some("one"));
        assert_eq!(lines.next(), None);

        emit("two");
        emit("three");
        let page = crate::reader::query_log_page(
            &path,
            false,
            &crate::reader::LogFilter::default(),
            10,
            None,
        )
        .unwrap();
        assert!(!page.incomplete);
        let messages: Vec<_> = page
            .events
            .iter()
            .map(|event| event.message.as_deref())
            .collect();
        assert_eq!(messages, [Some("three"), Some("two"), Some("one")]);
    }

    /// Names in `dir` that look like a leaked trim temp file
    /// (`runtime-trace.tmp.<pid>.<nanos>`).
    fn trim_temp_names(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("runtime-trace.tmp."))
            .collect()
    }

    /// Worker state over a fresh log in `dir`, for calling the trim directly
    /// from the test thread (the failure seam is thread-local).
    fn trim_state(dir: &Path, max_entries: usize) -> Arc<WorkerState> {
        let mut policy = detached_enabled_policy(dir);
        policy.max_entries = max_entries;
        // The default log path sits in a `state/` subdirectory, which the
        // detached policy has not necessarily created.
        fs::create_dir_all(policy.path.parent().unwrap()).unwrap();
        Arc::new(WorkerState {
            policy,
            worker_dead: Arc::new(AtomicBool::new(false)),
            line_count: AtomicU64::new(0),
            rolling_rows: AtomicU64::new(ROLLING_ROWS_UNKNOWN),
            next_archive_seq: AtomicU64::new(1),
            // A ledger of its own: what another test left unsettled is not
            // this fixture's to report.
            unsettled: Arc::default(),
            sync_attempts: AtomicU64::new(0),
            fail_syncs: AtomicBool::new(false),
            no_periodic_sync: AtomicBool::new(false),
        })
    }

    fn write_numbered_lines(path: &Path, count: usize) {
        let body: String = (0..count).map(|i| format!("{{\"n\":{i}}}\n")).collect();
        fs::write(path, body).unwrap();
    }

    /// Arms the failure seam for the current thread and disarms it on drop, so
    /// a failing assertion cannot leak the armed state into a later test.
    struct FailTrimRename;

    impl FailTrimRename {
        fn arm() -> Self {
            FAIL_BEFORE_TRIM_RENAME.with(|flag| flag.set(true));
            Self
        }
    }

    impl Drop for FailTrimRename {
        fn drop(&mut self) {
            FAIL_BEFORE_TRIM_RENAME.with(|flag| flag.set(false));
        }
    }

    #[test]
    fn failed_trim_removes_its_temp_file_and_keeps_the_log() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let state = trim_state(tmp.path(), 2);
        write_numbered_lines(&state.policy.path, 5);
        let before = fs::read(&state.policy.path).unwrap();

        {
            let _armed = FailTrimRename::arm();
            assert!(trim_to_last_entries(&state).is_err());
        }

        assert_eq!(
            trim_temp_names(state.policy.path.parent().unwrap()),
            Vec::<String>::new(),
            "a trim that fails after writing its temp file must remove it"
        );
        assert_eq!(
            fs::read(&state.policy.path).unwrap(),
            before,
            "a failed trim must leave the active log untouched"
        );
    }

    #[test]
    fn successful_trim_leaves_no_temp_file() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let state = trim_state(tmp.path(), 2);
        write_numbered_lines(&state.policy.path, 5);

        trim_to_last_entries(&state).unwrap();

        assert_eq!(
            trim_temp_names(state.policy.path.parent().unwrap()),
            Vec::<String>::new()
        );
        assert_eq!(count_lines(&state.policy.path), 2);
        let kept = fs::read_to_string(&state.policy.path).unwrap();
        assert_eq!(kept, "{\"n\":3}\n{\"n\":4}\n");
    }

    #[test]
    fn rolling_writer_leaves_no_temp_file_behind() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        install_writer(tmp.path(), 3);

        for i in 0..10 {
            let mut ev = LogEvent::new(Severity::Info, "test", EventCategory::Agent);
            ev.message = Some(format!("event-{i}"));
            record_event(ev);
        }
        flush_for_test().unwrap();

        let dir = runtime_trace_path()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        assert_eq!(trim_temp_names(&dir), Vec::<String>::new());
    }

    /// The `message` of every row in the log at `path`, oldest first.
    fn logged_messages(path: &Path) -> Vec<String> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let row: Value = serde_json::from_str(line).unwrap();
                row["message"].as_str().unwrap().to_string()
            })
            .collect()
    }

    fn messages(prefix: &str, range: std::ops::RangeInclusive<usize>) -> Vec<String> {
        range.map(|i| format!("{prefix}-{i}")).collect()
    }

    /// Appends rows to the log the way another process's writer would: straight
    /// to the file, where the installed worker's own count cannot see them.
    fn append_rows_from_another_writer(path: &Path, prefix: &str, count: usize) {
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        for i in 0..count {
            let mut ev = LogEvent::new(Severity::Info, "test", EventCategory::Agent);
            ev.message = Some(format!("{prefix}-{i}"));
            serde_json::to_writer(&mut file, &ev).unwrap();
            file.write_all(b"\n").unwrap();
        }
    }

    /// Appends one event the way the worker does, on the calling thread, to a
    /// state that is not the installed writer. A row that another test fires
    /// through the capture layer goes to the installed writer, so it cannot
    /// land in this state's file and shift a count the test asserts on.
    fn append_event(state: &Arc<WorkerState>, msg: &str) {
        let mut ev = LogEvent::new(Severity::Info, "test", EventCategory::Agent);
        ev.message = Some(msg.to_string());
        write_one(state, &serde_json::to_value(&ev).unwrap(), false).unwrap();
    }

    #[test]
    fn rolling_trim_threshold_adds_a_quarter_of_the_cap() {
        // Under four there is no slack: the trim runs on every append past the cap.
        assert_eq!(rolling_trim_threshold(1), 1);
        assert_eq!(rolling_trim_threshold(3), 3);
        assert_eq!(rolling_trim_threshold(4), 5);
        assert_eq!(rolling_trim_threshold(200), 250);
        assert_eq!(rolling_trim_threshold(usize::MAX), usize::MAX as u64);
    }

    #[test]
    fn rolling_writer_trims_only_once_the_slack_is_used_up() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        // A cap of 8 leaves room for two more rows before a trim.
        let state = trim_state(tmp.path(), 8);
        let path = state.policy.path.clone();

        for i in 0..10 {
            append_event(&state, &format!("event-{i}"));
            assert_eq!(
                count_lines(&path),
                i + 1,
                "no row is dropped at or under the threshold"
            );
        }

        append_event(&state, "event-10");
        assert_eq!(logged_messages(&path), messages("event", 3..=10));
    }

    #[test]
    fn rolling_writer_always_holds_the_newest_max_entries() {
        const CAP: usize = 8;
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let state = trim_state(tmp.path(), CAP);
        let path = state.policy.path.clone();

        for i in 0..60 {
            append_event(&state, &format!("event-{i}"));
            let logged = logged_messages(&path);
            let rows = logged.len();
            assert!(rows >= (i + 1).min(CAP), "{rows} rows after event-{i}");
            assert!(
                rows as u64 <= rolling_trim_threshold(CAP),
                "{rows} rows after event-{i}"
            );
            // Whatever the file holds is the newest run, in order, no gaps.
            assert_eq!(logged, messages("event", i + 1 - rows..=i));
        }
    }

    #[test]
    fn rolling_writer_counts_the_rows_it_starts_with() {
        let _guard = WRITER_TEST_LOCK.lock();
        // Every emit below also goes to the broadcast hook, if one is set.
        let _hook_guard = crate::broadcast::HOOK_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        // Ten rows written under a cap that leaves them all in place.
        install_writer(tmp.path(), 100);
        let path = runtime_trace_path().unwrap();
        for i in 0..10 {
            emit(&format!("seed-{i}"));
        }

        // Reloading with a cap of 8 starts a new worker over the same file,
        // which already sits at that worker's threshold of ten.
        install_writer(tmp.path(), 8);
        emit("first");

        // This test runs on the installed writer, to cover the count a new
        // worker starts with, so a row another test fires through the capture
        // layer can land in this file too. Whichever append came first after
        // the reload had to count the rows already there and trim, and
        // `seed-0` has more than eight rows after it.
        let logged: Vec<String> = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|row| row["message"].as_str().map(str::to_string))
            .collect();
        assert!(!logged.iter().any(|m| m == "seed-0"), "{logged:?}");
        assert!(logged.iter().any(|m| m == "first"), "{logged:?}");
        assert!(count_lines(&path) as u64 <= rolling_trim_threshold(8));
    }

    #[test]
    fn rolling_writer_trims_back_to_the_cap_after_another_writer_appends() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let state = trim_state(tmp.path(), 8);
        let path = state.policy.path.clone();

        for i in 0..5 {
            append_event(&state, &format!("event-{i}"));
        }
        // Six rows this worker's count does not include: 11 on disk, already
        // past the threshold of 10.
        append_rows_from_another_writer(&path, "other", 6);

        // The worker trims by its own count, which is at the threshold five
        // appends later and past it on the sixth.
        for i in 5..10 {
            append_event(&state, &format!("event-{i}"));
        }
        assert_eq!(count_lines(&path), 16);

        // The trim reads the file, so it finds the other writer's rows and
        // keeps the newest eight of everything.
        append_event(&state, "event-10");
        let mut expected = messages("other", 4..=5);
        expected.extend(messages("event", 5..=10));
        assert_eq!(logged_messages(&path), expected);

        // And the count it resumes from is the real one.
        append_event(&state, "event-11");
        append_event(&state, "event-12");
        assert_eq!(count_lines(&path), 10);
        append_event(&state, "event-13");
        assert_eq!(count_lines(&path), 8);
    }

    #[test]
    fn rolling_window_rereads_the_file_after_a_failed_trim() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        // A cap of 4 trims past 5 rows.
        let state = trim_state(tmp.path(), 4);
        let path = state.policy.path.clone();
        let append = |n: usize| {
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(file, "{{\"n\":{n}}}").unwrap();
        };

        write_numbered_lines(&path, 5);
        trim_rolling_window(&state).unwrap();
        assert_eq!(state.rolling_rows.load(Ordering::Relaxed), 5);

        append(5);
        {
            let _armed = FailTrimRename::arm();
            assert!(trim_rolling_window(&state).is_err());
        }
        assert_eq!(count_lines(&path), 6, "a failed trim drops nothing");
        assert_eq!(
            state.rolling_rows.load(Ordering::Relaxed),
            ROLLING_ROWS_UNKNOWN,
            "the count from before the failed trim must not be reused"
        );

        append(6);
        trim_rolling_window(&state).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\"n\":3}\n{\"n\":4}\n{\"n\":5}\n{\"n\":6}\n"
        );
        assert_eq!(
            state.rolling_rows.load(Ordering::Relaxed),
            ROLLING_ROWS_UNKNOWN,
            "a trim that worked is also followed by a fresh read"
        );

        append(7);
        trim_rolling_window(&state).unwrap();
        assert_eq!(state.rolling_rows.load(Ordering::Relaxed), 5);
    }

    #[test]
    fn rolling_writer_rereads_the_file_after_a_failed_write() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let state = trim_state(tmp.path(), 8);
        let path = state.policy.path.clone();
        // The worker loop itself, since that is what drops the count after a
        // failed write, on a channel of its own rather than as the installed
        // writer.
        let (tx, rx) = sync_channel::<WriterJob>(4);
        let worker = {
            let state = Arc::clone(&state);
            thread::spawn(move || worker_main(rx, state))
        };
        // Queues one event and waits for the worker to get past it. The
        // result is the flush's, which fails when the log cannot be opened.
        let write = |msg: &str| -> Result<()> {
            let mut ev = LogEvent::new(Severity::Info, "test", EventCategory::Agent);
            ev.message = Some(msg.to_string());
            tx.send(WriterJob::Write(serde_json::to_value(&ev).unwrap()))
                .unwrap();
            let (ack_tx, ack_rx) = sync_channel(0);
            tx.send(WriterJob::Flush(ack_tx)).unwrap();
            ack_rx.recv().unwrap()
        };

        for i in 0..5 {
            write(&format!("event-{i}")).unwrap();
        }

        // A directory where the log should be: the next write cannot open it.
        let aside = path.with_extension("aside");
        fs::rename(&path, &aside).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(write("lost").is_err());
        fs::remove_dir(&path).unwrap();
        fs::rename(&aside, &path).unwrap();

        // Meanwhile another writer has taken the file to the threshold.
        append_rows_from_another_writer(&path, "other", 5);
        assert_eq!(count_lines(&path), 10);

        // Counting on from five would put this append at six and leave eleven
        // rows on disk. Reading the file finds eleven and trims.
        write("event-5").unwrap();
        let mut expected = messages("event", 3..=4);
        expected.extend(messages("other", 0..=4));
        expected.push("event-5".to_string());
        assert_eq!(logged_messages(&path), expected);

        drop(tx);
        worker.join().unwrap();
    }

    #[test]
    fn rolling_writer_drops_nothing_when_the_file_shrank_under_it() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let state = trim_state(tmp.path(), 8);
        let path = state.policy.path.clone();

        for i in 0..10 {
            append_event(&state, &format!("event-{i}"));
        }
        // Something else cuts the file to its first three rows while the
        // worker's count still says ten.
        let kept: String = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .take(3)
            .map(|line| format!("{line}\n"))
            .collect();
        fs::write(&path, kept).unwrap();

        // The count says this append needs a trim; the trim reads four rows,
        // under the cap, and leaves them alone.
        append_event(&state, "event-10");
        let mut expected = messages("event", 0..=2);
        expected.push("event-10".to_string());
        assert_eq!(logged_messages(&path), expected);

        // From there the worker counts the rows that are really in the file:
        // six more reach the threshold of ten, and the next one trims.
        for i in 11..17 {
            append_event(&state, &format!("event-{i}"));
        }
        assert_eq!(count_lines(&path), 10);
        append_event(&state, "event-17");
        let mut expected = vec!["event-10".to_string()];
        expected.extend(messages("event", 11..=17));
        assert_eq!(logged_messages(&path), expected);
    }

    #[test]
    fn ephemeral_attributes_reach_broadcast_but_never_disk() {
        let _guard = WRITER_TEST_LOCK.lock();
        let _hook_guard = crate::broadcast::HOOK_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        install_writer(tmp.path(), 10);

        let (tx, mut rx) = tokio::sync::broadcast::channel(8);
        crate::broadcast::set_broadcast_hook(tx);

        let mut ev = LogEvent::new(Severity::Info, "test", EventCategory::Channel);
        ev.message = Some("qr ready".to_string());
        ev.attributes = serde_json::json!({
            "login": { "state": "qr", "channel": "wechat.assistant" }
        });
        ev.ephemeral_attributes = serde_json::json!({
            "login": { "qr_payload": "SECRET-QR-PAYLOAD" }
        });
        record_event(ev);

        // Broadcast copy: ephemeral fields deep-merged into attributes.
        let broadcast = rx.try_recv().expect("broadcast copy delivered");
        assert_eq!(
            broadcast["attributes"]["login"]["qr_payload"],
            "SECRET-QR-PAYLOAD"
        );
        assert_eq!(broadcast["attributes"]["login"]["state"], "qr");

        // Persisted copy: the credential never lands on disk.
        flush_for_test().unwrap();
        let path = runtime_trace_path().unwrap();
        let contents = fs::read_to_string(&path).unwrap();
        assert!(
            !contents.contains("SECRET-QR-PAYLOAD"),
            "persisted JSONL must not contain ephemeral credentials: {contents}"
        );
        assert!(
            contents.contains("\"state\":\"qr\""),
            "persisted JSONL keeps the lifecycle state: {contents}"
        );
        let line: Value = serde_json::from_str(contents.lines().next().unwrap()).unwrap();
        assert!(line["attributes"]["login"].get("qr_payload").is_none());
        assert!(line.get("ephemeral_attributes").is_none());
        // The broadcast-only fail-closed marker also never reaches disk.
        assert!(line.get(EPHEMERAL_BROADCAST_MARKER).is_none());

        crate::broadcast::clear_broadcast_hook();
    }

    /// A frame carrying `ephemeral_attributes` is stamped with the
    /// fail-closed marker on the broadcast copy so an SSE layer that cannot
    /// authenticate its subscribers can withhold the pairing secret. A frame
    /// with no ephemeral attributes is never stamped.
    #[test]
    fn broadcast_frame_marks_ephemeral_credentials_for_fail_closed_delivery() {
        let _guard = WRITER_TEST_LOCK.lock();
        let _hook_guard = crate::broadcast::HOOK_TEST_LOCK.lock();

        let (tx, mut rx) = tokio::sync::broadcast::channel(8);
        crate::broadcast::set_broadcast_hook(tx);

        let mut with_secret = LogEvent::new(Severity::Info, "test", EventCategory::Channel);
        with_secret.attributes = serde_json::json!({ "login": { "state": "qr" } });
        with_secret.ephemeral_attributes =
            serde_json::json!({ "login": { "qr_payload": "SECRET-QR-PAYLOAD" } });
        record_event(with_secret);
        let framed = rx.try_recv().expect("broadcast copy delivered");
        assert_eq!(
            framed[EPHEMERAL_BROADCAST_MARKER], true,
            "credential-bearing frame must be marked for fail-closed delivery: {framed}"
        );

        let mut no_secret = LogEvent::new(Severity::Info, "test", EventCategory::Channel);
        no_secret.attributes = serde_json::json!({ "login": { "state": "connected" } });
        record_event(no_secret);
        let plain = rx.try_recv().expect("broadcast copy delivered");
        assert!(
            plain.get(EPHEMERAL_BROADCAST_MARKER).is_none(),
            "credential-free frame must not be marked: {plain}"
        );

        crate::broadcast::clear_broadcast_hook();
    }

    #[test]
    fn deep_merge_prefers_ephemeral_on_conflict_and_recurses() {
        let mut target = serde_json::json!({
            "login": { "state": "qr", "attempt": 1 },
            "other": "kept"
        });
        let incoming = serde_json::json!({
            "login": { "qr_payload": "p", "attempt": 2 }
        });
        deep_merge(&mut target, &incoming);
        assert_eq!(target["login"]["state"], "qr");
        assert_eq!(target["login"]["qr_payload"], "p");
        assert_eq!(target["login"]["attempt"], 2);
        assert_eq!(target["other"], "kept");
    }

    #[test]
    fn disabled_storage_does_not_write_file() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = LogConfig {
            log_persistence: "none".into(),
            ..LogConfig::default()
        };
        init_from_config(&cfg, tmp.path());

        let event = LogEvent::new(Severity::Info, "test", EventCategory::Agent);
        record_event(event);

        let path = runtime_trace_path().unwrap();
        assert!(
            !path.exists(),
            "no file should exist when storage is disabled"
        );
    }

    #[test]
    fn reinit_applies_changed_rotation_policy() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        install_rotating(tmp.path(), 0, false, 0, 0);

        emit("before-reload");
        flush_for_test().unwrap();

        let path = runtime_trace_path().unwrap();
        assert!(
            list_archives(&path).unwrap().is_empty(),
            "size rotation should be disabled before re-init"
        );
        assert_eq!(total_events(&path), 1);

        install_rotating(tmp.path(), 1, false, 1, 0);
        emit("after-reload");
        flush_for_test().unwrap();

        let archives = list_archives(&path).unwrap();
        assert_eq!(
            archives.len(),
            1,
            "re-init should apply the new byte budget and rotate on the next append"
        );
        assert_eq!(
            total_events(&path),
            2,
            "re-init must preserve already-written events while applying the new policy"
        );
    }

    #[test]
    fn reinit_can_disable_persistence_without_restart() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        install_writer(tmp.path(), 10);

        emit("persisted-before-disable");
        flush_for_test().unwrap();

        let path = runtime_trace_path().unwrap();
        assert_eq!(count_lines(&path), 1);

        let cfg = LogConfig {
            log_persistence: "none".into(),
            ..LogConfig::default()
        };
        init_from_config(&cfg, tmp.path());

        emit("not-persisted-after-disable");
        // Disabled policy has no worker; flush is a no-op. Prior writes were
        // drained by the shutdown path inside init_from_config.
        flush_for_test().unwrap();

        assert_eq!(
            count_lines(&path),
            1,
            "disabled persistence after re-init should stop appending without deleting existing logs"
        );
    }

    #[test]
    fn reinit_shuts_down_previous_worker_before_installing_new() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        install_writer(tmp.path(), 10);

        let first = current_state().expect("writer installed");
        let first_dead = Arc::clone(&first.worker_dead);
        assert!(
            !first_dead.load(Ordering::Acquire),
            "fresh worker should be alive"
        );
        // Re-init with a different policy must tear down the first worker
        // before installing the second, even while this test holds a state
        // clone (and therefore another sender) across the handoff.
        install_rotating(tmp.path(), 0, false, 0, 0);

        assert!(
            first_dead.load(Ordering::Acquire),
            "previous worker must exit during re-init so it cannot race the new policy"
        );
        let second = current_state().expect("replacement writer installed");
        assert!(
            !second.worker_dead.load(Ordering::Acquire),
            "replacement worker should be alive"
        );
        // The replacement must not share the previous worker_dead flag —
        // that would mean the old Arc was reused rather than replaced.
        assert!(
            !Arc::ptr_eq(&first_dead, &second.worker_dead),
            "re-init must install a fresh WriterState, not mutate the old one"
        );
    }

    #[test]
    fn reinit_waits_past_shutdown_warning_before_replacing_writer() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        install_writer(tmp.path(), 100);

        let first = current_state().expect("writer installed");
        let (entered_tx, entered_rx) = sync_channel(0);
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        first
            .tx
            .send(WriterJob::Pause {
                entered: entered_tx,
                release: release_rx,
            })
            .unwrap();
        entered_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("old worker should enter the deterministic pause");

        let mut late_old = LogEvent::new(Severity::Info, "test", EventCategory::Agent);
        late_old.message = Some("old-worker-after-warning".to_string());
        first
            .tx
            .send(WriterJob::Write(serde_json::to_value(late_old).unwrap()))
            .unwrap();
        drop(first);

        let cfg = LogConfig {
            log_persistence: "rolling".into(),
            log_persistence_max_entries: 100,
            ..LogConfig::default()
        };
        let dir = tmp.path().to_path_buf();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let reinit = thread::spawn(move || {
            init_from_config_with_migration_and_shutdown_warning(
                &cfg,
                &dir,
                |_| Ok(()),
                Duration::from_millis(20),
            );
            done_tx.send(()).unwrap();
        });

        let handoff_start = Instant::now();
        while handoff_buffer().lock().is_none() {
            assert!(
                handoff_start.elapsed() < Duration::from_secs(1),
                "re-init should activate the handoff buffer"
            );
            thread::sleep(Duration::from_millis(1));
        }
        assert!(
            done_rx.recv_timeout(Duration::from_millis(60)).is_err(),
            "re-init must not install a replacement after only reaching the warning threshold"
        );
        let mut accepted = LogEvent::new(Severity::Info, "test", EventCategory::Agent);
        accepted.message = Some("accepted-during-timeout-handoff".to_string());
        record_event(accepted);

        release_tx.send(()).unwrap();
        done_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("re-init should finish after the old worker resumes and exits");
        reinit.join().unwrap();
        flush_for_test().unwrap();

        let path = runtime_trace_path().unwrap();
        let messages: Vec<String> = fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter_map(|event| {
                event
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect();
        assert!(
            messages
                .iter()
                .any(|message| message == "old-worker-after-warning")
        );
        assert!(
            messages
                .iter()
                .any(|message| message == "accepted-during-timeout-handoff"),
            "an event accepted past the shutdown warning must survive after exclusive ownership transfers"
        );
    }

    #[test]
    fn reinit_preserves_event_accepted_while_migrating() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        install_writer(tmp.path(), 100);
        emit("before-reload");

        let path = runtime_trace_path().unwrap();
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(
            file,
            r#"{{"id":"legacy-id","timestamp":"2026-05-15T19:00:00Z","event_type":"legacy-test","message":"legacy-row"}}"#
        )
        .unwrap();
        file.sync_all().unwrap();

        let cfg = LogConfig {
            log_persistence: "rolling".into(),
            log_persistence_max_entries: 100,
            ..LogConfig::default()
        };
        let (start_tx, start_rx) = std::sync::mpsc::channel();
        let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
        let producer = thread::spawn(move || {
            start_rx.recv().unwrap();
            let mut event = LogEvent::new(Severity::Info, "test", EventCategory::Agent);
            event.message = Some("accepted-during-migration".to_string());
            record_event(event);
            accepted_tx.send(()).unwrap();
        });

        init_from_config_with_migration(&cfg, tmp.path(), |migration_path| {
            start_tx.send(()).unwrap();
            accepted_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("concurrent event should be accepted into the handoff buffer");
            migrate::migrate_legacy_jsonl_in_place(migration_path)
        });
        producer.join().unwrap();
        flush_for_test().unwrap();

        let events: Vec<Value> = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(
            events.iter().any(|event| {
                event.get("message").and_then(Value::as_str) == Some("accepted-during-migration")
            }),
            "an event accepted during migration must be replayed to the replacement writer"
        );
        assert!(
            events.iter().any(|event| {
                event.get("id").and_then(Value::as_str) == Some("legacy-id")
                    && event.get("schema_version").and_then(Value::as_u64) == Some(2)
            }),
            "the legacy row should still be migrated during the quiescent handoff"
        );
    }

    #[test]
    fn migration_makes_unterminated_tail_safe_for_first_writer_append() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = LogConfig {
            log_persistence: "full".into(),
            ..LogConfig::default()
        };
        let path = ResolvedPolicy::from_config(&cfg, tmp.path()).path;
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"id":"legacy-id","timestamp":"2026-05-15T19:00:00Z","event_type":"legacy-test","message":"legacy-row"}"#,
        )
        .unwrap();

        init_from_config(&cfg, tmp.path());
        let mut event = LogEvent::new(Severity::Info, "test", EventCategory::Agent);
        event.message = Some("first-event-after-migration".to_string());
        record_event(event);
        flush_for_test().unwrap();

        let lines: Vec<Value> = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(lines.iter().any(|line| {
            line["id"] == "legacy-id" && line["schema_version"] == LogEvent::SCHEMA_VERSION
        }));
        assert!(
            lines
                .iter()
                .any(|line| line["message"] == "first-event-after-migration")
        );
    }

    fn assert_first_append_keeps_unterminated_tail_separate(tail: &[u8]) {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = LogConfig {
            log_persistence: "full".into(),
            ..LogConfig::default()
        };
        let path = ResolvedPolicy::from_config(&cfg, tmp.path()).path;
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, tail).unwrap();

        init_from_config(&cfg, tmp.path());
        emit("first-event-after-restart");

        let bytes = fs::read(&path).unwrap();
        let separator = bytes
            .iter()
            .position(|&byte| byte == b'\n')
            .expect("the writer must delimit both records");
        assert!(
            &bytes[..separator] == tail,
            "the original row must end before the newly appended JSON"
        );
        let event: LogEvent = serde_json::from_slice(&bytes[separator + 1..]).unwrap();
        assert_eq!(event.message.as_deref(), Some("first-event-after-restart"));
    }

    #[test]
    fn first_append_keeps_unterminated_current_row_separate() {
        let event = LogEvent::new(Severity::Info, "test", EventCategory::Agent);
        assert_first_append_keeps_unterminated_tail_separate(&serde_json::to_vec(&event).unwrap());
    }

    #[test]
    fn first_append_keeps_truncated_row_separate() {
        assert_first_append_keeps_unterminated_tail_separate(br#"{"schema_version":2,"message":"#);
    }

    #[test]
    fn daily_rotation_precedes_first_append_to_an_unterminated_log() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = LogConfig {
            log_persistence: "rotating".into(),
            log_persistence_rotate_daily: true,
            ..LogConfig::default()
        };
        let path = ResolvedPolicy::from_config(&cfg, tmp.path()).path;
        let event = LogEvent::new(Severity::Info, "test", EventCategory::Agent);
        let original = serde_json::to_vec(&event).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, &original).unwrap();
        set_mtime(&path, SystemTime::now() - Duration::from_secs(86_400));

        init_from_config(&cfg, tmp.path());
        emit("first-event-today");

        let archives = list_archives(&path).unwrap();
        assert_eq!(archives.len(), 1);
        assert_eq!(fs::read(&archives[0].0).unwrap(), original);
        let active: LogEvent = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(active.message.as_deref(), Some("first-event-today"));
    }

    // ── Rotation (StoragePolicy::Rotating) ───────────────────────

    fn install_rotating(
        dir: &Path,
        max_bytes: u64,
        rotate_daily: bool,
        max_files: usize,
        max_age_days: u64,
    ) {
        let cfg = LogConfig {
            log_persistence: "rotating".into(),
            log_persistence_max_bytes: max_bytes,
            log_persistence_rotate_daily: rotate_daily,
            log_persistence_retention_max_files: max_files,
            log_persistence_retention_max_age_days: max_age_days,
            ..LogConfig::default()
        };
        init_from_config(&cfg, dir);
    }

    fn emit(msg: &str) {
        let mut ev = LogEvent::new(Severity::Info, "test", EventCategory::Agent);
        ev.message = Some(msg.to_string());
        record_event(ev);
        // JSONL fsync runs off the async hot path, so `record_event` returns
        // before the line is on disk. Tests that assert on the log file
        // immediately after emitting must flush first (the explicit idiom used
        // throughout this module); folding it into `emit` keeps every
        // emit-then-read test correct — notably the `reinit_*` tests, which
        // read the file right after emitting.
        flush_for_test().unwrap();
    }

    fn set_mtime(path: &Path, when: SystemTime) {
        OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    fn count_lines(path: &Path) -> usize {
        fs::read_to_string(path)
            .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
            .unwrap_or(0)
    }

    /// Total events preserved across the active file plus every archive.
    fn total_events(active: &Path) -> usize {
        let mut n = count_lines(active);
        for (p, _) in list_archives(active).unwrap() {
            n += count_lines(&p);
        }
        n
    }

    #[test]
    fn rotating_size_triggers_archive_without_data_loss() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        // Tiny byte budget; daily off so only size drives rotation.
        install_rotating(tmp.path(), 200, false, 0, 0);

        for i in 0..20 {
            emit(&format!("event-{i}"));
        }

        flush_for_test().unwrap();
        let path = runtime_trace_path().unwrap();
        let archives = list_archives(&path).unwrap();
        assert!(
            !archives.is_empty(),
            "size rotation should have produced at least one archive"
        );
        // Rotation archives rather than discards: every event is still on disk.
        assert_eq!(
            total_events(&path),
            20,
            "no events should be lost across rotation"
        );
    }

    #[test]
    fn rotating_daily_archives_previous_day_file() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        install_rotating(tmp.path(), 0, true, 0, 0); // daily only

        let path = runtime_trace_path().unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Seed an active file last written two days ago.
        fs::write(&path, "{\"message\":\"yesterday\"}\n").unwrap();
        set_mtime(&path, SystemTime::now() - Duration::from_secs(2 * 86_400));

        // Today's first event must archive the stale file and start fresh.
        emit("today");

        flush_for_test().unwrap();
        let archives = list_archives(&path).unwrap();
        assert_eq!(
            archives.len(),
            1,
            "the previous-day file should be archived exactly once"
        );
        let archive_body = fs::read_to_string(&archives[0].0).unwrap();
        assert!(archive_body.contains("yesterday"));
        assert!(!archive_body.contains("today"));
        let active_body = fs::read_to_string(&path).unwrap();
        assert!(active_body.contains("today"));
        assert!(!active_body.contains("yesterday"));
    }

    #[test]
    fn rotating_without_triggers_keeps_all_in_active_file() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        // No size budget and no daily boundary: behaves like `full`.
        install_rotating(tmp.path(), 0, false, 0, 0);

        for i in 0..15 {
            emit(&format!("e-{i}"));
        }

        flush_for_test().unwrap();
        let path = runtime_trace_path().unwrap();
        assert!(
            list_archives(&path).unwrap().is_empty(),
            "no rotation should occur when both triggers are disabled"
        );
        assert_eq!(total_events(&path), 15);
    }

    #[test]
    fn full_mode_persists_all_without_trim_or_rotation() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        // Backwards-compat: `full` ignores max_entries and never rotates.
        let cfg = LogConfig {
            log_persistence: "full".into(),
            log_persistence_max_entries: 2,
            ..LogConfig::default()
        };
        init_from_config(&cfg, tmp.path());

        for i in 0..6 {
            emit(&format!("f-{i}"));
        }

        flush_for_test().unwrap();
        let path = runtime_trace_path().unwrap();
        assert_eq!(total_events(&path), 6, "full keeps every event");
        assert!(list_archives(&path).unwrap().is_empty());
    }

    #[test]
    fn retention_prunes_oldest_archives_by_count() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        install_rotating(tmp.path(), 0, false, 2, 0); // keep newest 2

        let path = runtime_trace_path().unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let dir = path.parent().unwrap();
        let base = SystemTime::now() - Duration::from_secs(10 * 86_400);
        let mut archives = Vec::new();
        for i in 0..4u64 {
            let p = dir.join(format!("runtime-trace.2026010{i}-000000.jsonl"));
            fs::write(&p, "{}\n").unwrap();
            set_mtime(&p, base + Duration::from_secs(i * 3_600));
            archives.push(p);
        }

        run_retention(&current_state().unwrap().policy);

        assert!(
            !archives[0].exists() && !archives[1].exists(),
            "the two oldest archives should be pruned"
        );
        assert!(
            archives[2].exists() && archives[3].exists(),
            "the two newest archives should be kept"
        );
    }

    #[test]
    fn retention_prunes_archives_by_age() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        install_rotating(tmp.path(), 0, false, 0, 1); // keep <= 1 day, no count cap

        let path = runtime_trace_path().unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let dir = path.parent().unwrap();
        let old = dir.join("runtime-trace.20260101-000000.jsonl");
        let recent = dir.join("runtime-trace.20260109-000000.jsonl");
        fs::write(&old, "{}\n").unwrap();
        fs::write(&recent, "{}\n").unwrap();
        set_mtime(&old, SystemTime::now() - Duration::from_secs(3 * 86_400));
        set_mtime(&recent, SystemTime::now() - Duration::from_secs(3_600));

        run_retention(&current_state().unwrap().policy);

        assert!(!old.exists(), "archive older than the age cap is pruned");
        assert!(recent.exists(), "recent archive is kept");
    }

    #[test]
    fn a_rotation_under_a_policy_that_owns_no_archives_is_refused_and_leaves_the_log() {
        // Nothing reaches `rotate_active` under these policies today. If a later
        // change did, it would stamp a number that was never seeded from disk, so
        // it must refuse before it claims a number or touches the log, in release
        // builds as well as debug ones.
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        for storage in [
            StoragePolicy::Rolling,
            StoragePolicy::Full,
            StoragePolicy::None,
        ] {
            let mut policy = detached_enabled_policy(tmp.path());
            policy.storage = storage;
            fs::create_dir_all(policy.path.parent().unwrap()).unwrap();
            fs::write(&policy.path, "{\"n\":1}\n").unwrap();
            let state = Arc::new(WorkerState {
                policy,
                worker_dead: Arc::new(AtomicBool::new(false)),
                line_count: AtomicU64::new(0),
                rolling_rows: AtomicU64::new(ROLLING_ROWS_UNKNOWN),
                next_archive_seq: AtomicU64::new(1),
                unsettled: Arc::default(),
                sync_attempts: AtomicU64::new(0),
                fail_syncs: AtomicBool::new(false),
                no_periodic_sync: AtomicBool::new(false),
            });

            let err = rotate_active(&state, Utc::now())
                .expect_err("a rotation under a policy without archives must be refused");

            assert!(
                err.to_string().contains("does not own archives"),
                "{storage:?}: {err:#}"
            );
            assert_eq!(
                fs::read_to_string(&state.policy.path).unwrap(),
                "{\"n\":1}\n",
                "{storage:?}: the log must be untouched"
            );
            assert_eq!(
                state.next_archive_seq.load(Ordering::Relaxed),
                1,
                "{storage:?}: no number may be claimed"
            );
            assert!(
                list_archives(&state.policy.path).unwrap().is_empty(),
                "{storage:?}: no archive may be created"
            );
        }
    }

    #[test]
    fn archive_path_leads_with_the_sequence_and_dedupes_on_collision() {
        use chrono::TimeZone;
        let tmp = tempfile::tempdir().unwrap();
        let active = tmp.path().join("runtime-trace.jsonl");
        let when = Utc.with_ymd_and_hms(2026, 6, 24, 3, 15, 0).unwrap();

        // The sequence leads the name so readers can order segments by name
        // alone; the stamp stays for operators reading the directory.
        let a1 = archive_path(&active, when, 1).unwrap();
        assert_eq!(
            a1.file_name().unwrap().to_str().unwrap(),
            "runtime-trace.0000000001-20260624-031500.jsonl"
        );

        // A number already taken on disk is skipped rather than reused, so two
        // archives never share an ordering key.
        fs::write(&a1, "x").unwrap();
        let a2 = archive_path(&active, when, 1).unwrap();
        assert_eq!(
            a2.file_name().unwrap().to_str().unwrap(),
            "runtime-trace.0000000002-20260624-031500.jsonl"
        );
    }

    #[test]
    fn archive_sequence_never_reuses_a_number_after_retention_wipes_every_archive() {
        // The cursor contract says an archive sequence is never reused, so a
        // cursor naming a pruned segment stays unresolvable and the reader can
        // honestly report the end of history. Deriving the next number only
        // from the archives still on disk breaks that at one boundary: age
        // retention can delete every numbered archive, and a restart would then
        // begin again at 1. A client still holding `1:<off>` would have it bind
        // to an unrelated future archive and be shown history it never asked
        // for. A sidecar records the highest number ever issued so the series
        // survives that wipe.
        let tmp = tempfile::tempdir().unwrap();
        let active = tmp.path().join("runtime-trace.jsonl");
        fs::write(&active, "").unwrap();

        // Rotations reached sequence 5, then retention removed every archive.
        record_seq_watermark(&active, 5);
        assert!(
            list_archives(&active)
                .unwrap()
                .iter()
                .all(|(_, order)| !matches!(order, ArchiveOrder::Seq(_))),
            "test setup: no numbered archive may remain on disk"
        );

        assert_eq!(
            seed_archive_seq(&active),
            6,
            "the series must resume past every number it has already issued, \
             even with no archive left to read it from"
        );
    }

    #[test]
    fn archive_sequence_prefers_whichever_source_is_higher() {
        // Both sources bound the series: the archives still on disk and the
        // recorded high-water mark. Whichever is higher wins, so neither a
        // stale sidecar nor a wiped directory can pull the series backwards.
        let tmp = tempfile::tempdir().unwrap();
        let active = tmp.path().join("runtime-trace.jsonl");
        fs::write(&active, "").unwrap();
        fs::write(
            tmp.path()
                .join("runtime-trace.0000000012-20260624-031500.jsonl"),
            "x\n",
        )
        .unwrap();

        // Sidecar behind the archives: the archive on disk decides.
        record_seq_watermark(&active, 4);
        assert_eq!(seed_archive_seq(&active), 13);

        // Sidecar ahead of them: the watermark decides.
        record_seq_watermark(&active, 30);
        assert_eq!(seed_archive_seq(&active), 31);
    }

    #[test]
    fn archive_sequence_resumes_above_existing_archives() {
        // A restart recovers the counter from the names on disk. Reusing a
        // number would leave two archives ordered by an ambiguous key.
        let tmp = tempfile::tempdir().unwrap();
        let active = tmp.path().join("runtime-trace.jsonl");
        fs::write(&active, "").unwrap();
        fs::write(
            tmp.path()
                .join("runtime-trace.0000000007-20260624-031500.jsonl"),
            "x\n",
        )
        .unwrap();
        // A legacy archive contributes no number and must not disturb seeding.
        fs::write(
            tmp.path().join("runtime-trace.20260101-000000.jsonl"),
            "y\n",
        )
        .unwrap();

        assert_eq!(
            seed_archive_seq(&active),
            8,
            "the series must resume above the highest number already on disk"
        );
    }

    #[test]
    fn only_a_policy_that_owns_archives_reads_the_directory_for_the_sequence() {
        // Archive 7 and a watermark of 30 are on disk. `rotating` must resume
        // past both; every other policy never reads the number, so it must not
        // pay for a directory listing and starts from the empty-directory value.
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let mut policy = detached_enabled_policy(tmp.path());
        // The default log path sits in a `state/` subdirectory, and archives
        // are discovered next to the active file.
        let dir = policy.path.parent().unwrap().to_path_buf();
        fs::create_dir_all(&dir).unwrap();
        fs::write(&policy.path, "").unwrap();
        fs::write(
            dir.join("runtime-trace.0000000007-20260624-031500.jsonl"),
            "x\n",
        )
        .unwrap();
        record_seq_watermark(&policy.path, 30);
        assert!(
            list_archives(&policy.path)
                .unwrap()
                .iter()
                .any(|(_, order)| matches!(order, ArchiveOrder::Seq(7))),
            "test setup: archive 7 must be discoverable next to the active file"
        );

        for (storage, expected) in [
            (StoragePolicy::Rotating, 31),
            (StoragePolicy::Rolling, 1),
            (StoragePolicy::Full, 1),
            (StoragePolicy::None, 1),
        ] {
            policy.storage = storage;
            assert_eq!(
                initial_archive_seq(&policy),
                expected,
                "unexpected initial sequence for {storage:?}"
            );
        }
    }

    #[test]
    fn switching_from_rolling_to_rotating_resumes_past_existing_archives() {
        // A reload from `rolling` to `rotating` builds a new worker, and that
        // worker must seed its sequence from the disk even though the previous
        // one did not.
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        install_writer(tmp.path(), 10);
        let dir = runtime_trace_path()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("runtime-trace.0000000007-20260624-031500.jsonl"),
            "x\n",
        )
        .unwrap();

        let cfg = LogConfig {
            log_persistence: "rotating".into(),
            log_persistence_max_bytes: 0,
            log_persistence_rotate_daily: false,
            log_persistence_retention_max_files: 0,
            log_persistence_max_entries_per_segment: 2,
            ..LogConfig::default()
        };
        init_from_config(&cfg, tmp.path());
        let path = runtime_trace_path().unwrap();
        emit("event-1");
        emit("event-2");

        let highest = list_archives(&path)
            .unwrap()
            .into_iter()
            .filter_map(|(_, order)| match order {
                ArchiveOrder::Seq(n) => Some(n),
                ArchiveOrder::Legacy(_) => None,
            })
            .max();
        assert_eq!(
            highest,
            Some(8),
            "the first rotation after the reload must take the next number"
        );
    }

    #[test]
    fn split_base_ext_cases() {
        assert_eq!(
            split_base_ext("runtime-trace.jsonl"),
            ("runtime-trace", ".jsonl")
        );
        assert_eq!(split_base_ext("a.b.jsonl"), ("a.b", ".jsonl"));
        assert_eq!(split_base_ext("trace"), ("trace", ""));
        assert_eq!(split_base_ext(".hidden"), (".hidden", ""));
    }

    #[test]
    fn is_archive_core_matches_only_generated_shapes() {
        // `core` is the suffix with the base prefix and extension stripped, i.e.
        // exactly what `archive_path` puts between them: `<stamp>` or
        // `<stamp>.<counter>`.
        assert!(is_archive_core("20260624-031500")); // <stamp>
        assert!(is_archive_core("20260624-031500.1")); // <stamp>.<counter>
        assert!(is_archive_core("20260624-031500.42"));
        assert!(!is_archive_core("20260624-031500.backup"));
        assert!(!is_archive_core("20260624-031500.notes"));
        assert!(!is_archive_core("20260624-031500.1.2")); // counter is not multi-segment
        assert!(!is_archive_core("20260624-031500.")); // empty counter
        // Not a stamp at all.
        assert!(!is_archive_core("notes"));
        assert!(!is_archive_core("migrate.123.456"));
        assert!(!is_archive_core("2026-06-24")); // dashes in the wrong place
        assert!(!is_archive_core("20260624-0315000")); // too long
        // is_stamp is strict about the exact 15-char shape.
        assert!(is_stamp("20260624-031500"));
        assert!(!is_stamp("20260624-03150")); // too short
        assert!(!is_stamp("2026062a-031500")); // non-digit
    }

    #[test]
    fn rotation_through_append_prunes_to_retention_cap() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        // Every append rotates (max_bytes = 1); retention keeps the newest 2.
        install_rotating(tmp.path(), 1, false, 2, 0);

        for i in 0..10 {
            emit(&format!("event-{i}"));
        }

        flush_for_test().unwrap();
        let path = runtime_trace_path().unwrap();
        // Retention ran as a side effect of the real append path, capping the
        // archive set even though many more rotations occurred.
        assert_eq!(
            list_archives(&path).unwrap().len(),
            2,
            "retention cap should hold across rotations driven by append_line"
        );
    }

    #[test]
    fn rotating_size_and_daily_both_active() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        // Both triggers on, no retention so every event is preserved.
        install_rotating(tmp.path(), 200, true, 0, 0);

        let path = runtime_trace_path().unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Seed a stale (two-days-ago) active file.
        fs::write(&path, "{\"message\":\"old-day\"}\n").unwrap();
        set_mtime(&path, SystemTime::now() - Duration::from_secs(2 * 86_400));

        for i in 0..20 {
            emit(&format!("burst-{i}"));
        }

        flush_for_test().unwrap();
        let archives = list_archives(&path).unwrap();
        // Daily rotation archives the stale file; size rotation adds more.
        assert!(
            archives.len() >= 2,
            "expected a daily archive plus size archives, got {}",
            archives.len()
        );
        // 1 seeded event + 20 emitted, all preserved across active + archives.
        assert_eq!(total_events(&path), 21, "no events lost with both triggers");
        // The stale day's event lives in an archive, never in the active file.
        // (The active file may not exist if the final append also rotated; it is
        // recreated lazily on the next append, exactly as the reader expects.)
        let active = fs::read_to_string(&path).unwrap_or_default();
        assert!(
            !active.contains("old-day"),
            "stale day's event must not remain in the active file"
        );
        let archived_old_day = list_archives(&path).unwrap().iter().any(|(p, _)| {
            fs::read_to_string(p)
                .unwrap_or_default()
                .contains("old-day")
        });
        assert!(
            archived_old_day,
            "stale day's event must be preserved in an archive"
        );
    }

    #[test]
    fn rotating_extensionless_path_isolates_foreign_siblings() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        // Custom path with no extension; every append rotates; keep newest 1.
        let cfg = LogConfig {
            log_persistence: "rotating".into(),
            log_persistence_path: tmp.path().join("trace").to_string_lossy().into_owned(),
            log_persistence_max_bytes: 1,
            log_persistence_rotate_daily: false,
            log_persistence_retention_max_files: 1,
            ..LogConfig::default()
        };
        init_from_config(&cfg, tmp.path());
        let path = runtime_trace_path().unwrap();

        let foreign_plain = tmp.path().join("trace.notes");
        let foreign_stamped = tmp.path().join("trace.20260101-000000.notes");
        fs::write(&foreign_plain, "keep me\n").unwrap();
        fs::write(&foreign_stamped, "keep me too\n").unwrap();

        for i in 0..6 {
            emit(&format!("e-{i}"));
        }

        flush_for_test().unwrap();
        let archives = list_archives(&path).unwrap();
        assert_eq!(
            archives.len(),
            1,
            "retention cap applies for extension-less paths"
        );
        assert!(
            archives
                .iter()
                .all(|(p, _)| p != &foreign_plain && p != &foreign_stamped),
            "foreign siblings must not be classified as archives"
        );
        assert!(
            foreign_plain.exists() && foreign_stamped.exists(),
            "foreign siblings must survive retention"
        );
        for (p, _) in &archives {
            let name = p.file_name().unwrap().to_str().unwrap();
            assert!(
                is_archive_core(name.strip_prefix("trace.").unwrap()),
                "archive {name} must carry the exact archive shape"
            );
        }
    }

    #[test]
    fn retention_spares_stamp_prefixed_foreign_sibling_with_extension() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        // Default `.jsonl` path; every append rotates; keep newest 1.
        install_rotating(tmp.path(), 1, false, 1, 0);

        let path = runtime_trace_path().unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let dir = path.parent().unwrap();

        // A foreign file that starts with a valid stamp and carries the `.jsonl`
        // extension, but is NOT a shape `archive_path` generates. It must never
        // be classified as an archive nor pruned, no matter how many real
        // rotations the retention cap triggers.
        let foreign = dir.join("runtime-trace.20260101-000000.backup.jsonl");
        fs::write(&foreign, "do not delete\n").unwrap();

        for i in 0..6 {
            emit(&format!("e-{i}"));
        }

        flush_for_test().unwrap();
        let archives = list_archives(&path).unwrap();
        assert!(
            archives.iter().all(|(p, _)| p != &foreign),
            "stamp-prefixed foreign sibling must not be classified as an archive"
        );
        assert!(
            foreign.exists(),
            "stamp-prefixed foreign sibling must survive retention"
        );
        // Real archives are still pruned to the cap.
        assert_eq!(archives.len(), 1, "real archives are still capped");
    }

    #[test]
    fn rotating_entry_count_rotation_trigger() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = LogConfig {
            log_persistence: "rotating".into(),
            log_persistence_max_bytes: 0,
            log_persistence_rotate_daily: false,
            log_persistence_retention_max_files: 0,
            log_persistence_max_entries_per_segment: 2,
            ..LogConfig::default()
        };
        init_from_config(&cfg, tmp.path());
        let path = runtime_trace_path().unwrap();

        emit("event-1");
        emit("event-2");
        // The cap is 2; the active file now holds exactly cap entries, so the
        // next write triggers rotation (count >= cap after the append).
        let archives_before = list_archives(&path).unwrap();
        assert_eq!(
            archives_before.len(),
            1,
            "rotation must fire when segment reaches cap (>= cap trigger)"
        );
        emit("event-3");
        let archives = list_archives(&path).unwrap();
        assert_eq!(
            archives.len(),
            1,
            "entry-count cap must rotate the active file after cap+1 writes"
        );
        assert_eq!(
            total_events(&path),
            3,
            "all events preserved across active + archive"
        );
    }

    #[test]
    fn entry_count_seeded_at_cap_rotates_before_the_next_append() {
        // An operator enabling entry-count rotation on an existing log (or
        // reloading from another policy) can start with an active file that
        // already holds exactly `cap` rows. The counter is seeded from that
        // file, so the next append must rotate *first*: appending before
        // rotating would archive `cap + 1` rows and break the documented
        // "maximum N entries per segment" contract.
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        const CAP: usize = 3;

        // Seed an active file with exactly CAP non-empty JSONL rows before
        // any writer is installed.
        let state_dir = tmp.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let seeded = state_dir.join("runtime-trace.jsonl");
        let mut seed = String::new();
        for i in 0..CAP {
            let ev = LogEvent::new(Severity::Info, "test", EventCategory::Agent);
            let mut v = serde_json::to_value(&ev).unwrap();
            v["message"] = serde_json::Value::String(format!("seeded-{i}"));
            seed.push_str(&serde_json::to_string(&v).unwrap());
            seed.push('\n');
        }
        fs::write(&seeded, &seed).unwrap();
        assert_eq!(count_nonempty_lines(&seeded).unwrap(), CAP);

        let cfg = LogConfig {
            log_persistence: "rotating".into(),
            log_persistence_max_bytes: 0,
            log_persistence_rotate_daily: false,
            log_persistence_retention_max_files: 0,
            log_persistence_max_entries_per_segment: CAP,
            ..LogConfig::default()
        };
        init_from_config(&cfg, tmp.path());
        let path = runtime_trace_path().unwrap();
        assert_eq!(path, seeded, "writer must adopt the seeded active file");

        emit("post-seed");

        // No archive may exceed the cap.
        for (archive, _) in list_archives(&path).unwrap() {
            let n = count_nonempty_lines(&archive).unwrap();
            assert!(
                n <= CAP,
                "archive {} holds {n} entries, exceeding the cap of {CAP}",
                archive.display()
            );
        }
        // Nothing is lost: the seeded rows plus the new one are all on disk.
        assert_eq!(
            total_events(&path),
            CAP + 1,
            "seeded rows and the new append must all survive the rotation"
        );
    }

    #[test]
    fn entry_count_rotation_seeds_the_cap_with_a_damaged_line() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = LogConfig {
            log_persistence: "rotating".into(),
            log_persistence_max_bytes: 0,
            log_persistence_rotate_daily: false,
            log_persistence_max_entries_per_segment: 2,
            ..LogConfig::default()
        };
        let path = ResolvedPolicy::from_config(&cfg, tmp.path()).path;
        let mut seed =
            serde_json::to_vec(&LogEvent::new(Severity::Info, "test", EventCategory::Agent))
                .unwrap();
        seed.extend(b"\n\xff\n");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, &seed).unwrap();

        init_from_config(&cfg, tmp.path());
        emit("first after restart");

        let archives = list_archives(&path).unwrap();
        assert_eq!(
            archives.len(),
            1,
            "the seeded segment was already at its cap"
        );
        assert_eq!(fs::read(&archives[0].0).unwrap(), seed);
        let active: LogEvent = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(active.message.as_deref(), Some("first after restart"));
    }

    #[test]
    fn entry_count_seeded_over_cap_archives_the_existing_file_whole() {
        // Transition case: enabling entry-count rotation on a log that is
        // already larger than the cap, or reloading after the cap was lowered.
        // Splitting that file into cap-sized pieces would mean a full rewrite,
        // which is the O(file size) cost this trigger exists to avoid, so the
        // existing file is archived whole, once. Every archive after it holds
        // exactly `cap` entries.
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        const CAP: usize = 2;
        const SEEDED: usize = 5; // deliberately over the cap

        let state_dir = tmp.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let seeded = state_dir.join("runtime-trace.jsonl");
        let mut seed = String::new();
        for i in 0..SEEDED {
            let ev = LogEvent::new(Severity::Info, "test", EventCategory::Agent);
            let mut v = serde_json::to_value(&ev).unwrap();
            v["message"] = serde_json::Value::String(format!("seeded-{i}"));
            seed.push_str(&serde_json::to_string(&v).unwrap());
            seed.push('\n');
        }
        fs::write(&seeded, &seed).unwrap();

        let cfg = LogConfig {
            log_persistence: "rotating".into(),
            log_persistence_max_bytes: 0,
            log_persistence_rotate_daily: false,
            log_persistence_retention_max_files: 0,
            log_persistence_max_entries_per_segment: CAP,
            ..LogConfig::default()
        };
        init_from_config(&cfg, tmp.path());
        let path = runtime_trace_path().unwrap();

        emit("post-seed");

        // The transition archive holds the whole over-cap file, not `cap` rows.
        let archives = list_archives(&path).unwrap();
        assert_eq!(archives.len(), 1, "the seeded file is archived once");
        assert_eq!(
            count_nonempty_lines(&archives[0].0).unwrap(),
            SEEDED,
            "the pre-existing file is archived whole rather than split"
        );

        // Steady state resumes: the next `cap` appends produce a cap-sized archive.
        for i in 0..CAP {
            emit(&format!("steady-{i}"));
        }
        let archives = list_archives(&path).unwrap();
        assert_eq!(archives.len(), 2, "a second rotation fired at the cap");
        let mut sizes: Vec<usize> = archives
            .iter()
            .map(|(p, _)| count_nonempty_lines(p).unwrap())
            .collect();
        sizes.sort_unstable();
        assert_eq!(
            sizes,
            vec![CAP, SEEDED],
            "after the one-time transition archive, archives are cap-sized"
        );

        // Nothing is lost across the transition.
        assert_eq!(total_events(&path), SEEDED + 1 + CAP);
    }
}
