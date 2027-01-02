//! Live config publication storage.
//!
//! One canonical published pair — a [`Config`] plus its opaque
//! [`ConfigRevision`] — behind a single short reader lock. The
//! inward-facing types here are storage and access only: who may publish,
//! when writes serialize, and how commits are retained are owned by the
//! runtime's `LiveConfigAuthority` transaction, not by this module.
//!
//! Design constraints (issue 10892 / RFC 7897, ADR-012):
//!
//! * Readers observe the config and its revision as one pair; there is no
//!   way to read a config from one publication and a revision from
//!   another.
//! * [`LiveConfigHandle`] is read-only. It exposes no write guard and no
//!   writable `Arc`; publication happens only through the [`LiveConfig`]
//!   storage owner held by the authority.
//! * The revision is an opaque authority epoch (a random UUID) plus a
//!   checked sequence. Sequences compare only within one epoch; epochs
//!   are never ordered. A cloned [`LiveConfig`] retains its epoch, so
//!   authority clones and gateway retries share publication identity,
//!   while a full replacement constructs a fresh epoch.
//! * Advancing the sequence is checked: an exhausted epoch refuses to
//!   allocate the next revision *before* any irreversible persistence
//!   starts, and publication installs only the exact successor revision
//!   that was allocated.

use std::sync::Arc;

use parking_lot::RwLock;
use tokio::sync::watch;
use uuid::Uuid;

use crate::schema::Config;

/// Single-property limits the supervised CLI can publish to running consumers.
/// The RPC writer and CLI must agree on which environment overrides to protect.
pub fn is_live_limit(config: &Config, path: &str) -> bool {
    matches!(
        path,
        "pacing.step_timeout_secs" | "cost.daily_limit_usd" | "cost.monthly_limit_usd"
    ) || path
        .strip_prefix("runtime_profiles.")
        .and_then(|rest| rest.strip_suffix(".max_history_messages"))
        .is_some_and(|alias| {
            !alias.is_empty()
                && (!alias.contains('.') || config.runtime_profiles.contains_key(alias))
        })
}

/// Opaque identity of one authority generation's publication domain.
///
/// Random (UUID v4) and deliberately unordered: two epochs are either
/// equal or distinct, never "older"/"newer". Recency is judged by
/// comparing sequences within one epoch only.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct ConfigEpoch(Uuid);

impl ConfigEpoch {
    /// Allocate a fresh, previously unused epoch.
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for ConfigEpoch {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for ConfigEpoch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

/// Identity of one published config: authority epoch plus sequence.
///
/// Copyable and comparable for equality only. Order-sensitive questions
/// must go through [`ConfigRevision::same_epoch`] and
/// [`ConfigRevision::succeeds_within_epoch`], which refuse to compare
/// sequences across different epochs.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct ConfigRevision {
    epoch: ConfigEpoch,
    sequence: u64,
}

impl ConfigRevision {
    /// The authority generation that owns this revision.
    pub fn epoch(&self) -> ConfigEpoch {
        self.epoch
    }

    /// Publication sequence within this revision's epoch.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    /// The first revision of a fresh epoch.
    pub(crate) fn initial(epoch: ConfigEpoch) -> Self {
        Self { epoch, sequence: 0 }
    }

    /// Whether both revisions belong to the same authority epoch.
    pub fn same_epoch(&self, other: &Self) -> bool {
        self.epoch == other.epoch
    }

    /// Whether `self` is a later publication than `earlier`, comparing
    /// sequences only within a shared epoch. Two revisions from different
    /// epochs are never ordered; this returns `false` for them.
    pub fn succeeds_within_epoch(&self, earlier: &Self) -> bool {
        self.epoch == earlier.epoch && self.sequence > earlier.sequence
    }
}

/// Failures of the publication storage itself.
#[derive(Debug, thiserror::Error)]
pub enum LiveConfigError {
    /// The epoch's sequence space is exhausted, so no further publication
    /// identity is representable. Surfaced before irreversible
    /// persistence, never after a save.
    #[error("config revision sequence is exhausted for this authority epoch")]
    RevisionExhausted,
    /// A publication attempted to install a revision that is not the
    /// exact successor of the currently published one (for example a
    /// stale or repeated allocation). The published pair is unchanged.
    #[error("refusing to publish revision {allocated:?} over the current {current:?}")]
    NotSuccessor {
        allocated: ConfigRevision,
        current: ConfigRevision,
    },
}

/// The private published pair. Always read and written as one unit under
/// the storage lock; no code path can observe a config from one
/// publication paired with another revision.
struct PublishedPair {
    config: Config,
    revision: ConfigRevision,
}

/// Canonical live-config storage for one authority generation.
///
/// Cloning shares the storage (and therefore the epoch and sequence);
/// constructing a new `LiveConfig` starts a fresh epoch whose initial
/// publication is sequence zero. The paired state is private: readers go
/// through [`LiveConfigHandle`], and publication goes through
/// [`LiveConfig::next_revision`] plus [`LiveConfig::publish`] under the
/// owning transaction's serialization.
#[derive(Clone)]
pub struct LiveConfig {
    pair: Arc<RwLock<PublishedPair>>,
    // Wake-only. The revision and the data always come from the same pair.
    changes: watch::Sender<()>,
}

impl LiveConfig {
    /// Create the storage with `config` as the initial publication of a
    /// fresh epoch.
    pub fn new(config: Config) -> Self {
        Self {
            pair: Arc::new(RwLock::new(PublishedPair {
                config,
                revision: ConfigRevision::initial(ConfigEpoch::new()),
            })),
            changes: watch::channel(()).0,
        }
    }

    /// The read-only facade over this storage.
    pub fn handle(&self) -> LiveConfigHandle {
        LiveConfigHandle {
            pair: Arc::clone(&self.pair),
            changes: self.changes.subscribe(),
        }
    }

    /// The epoch all publications of this storage belong to.
    pub fn epoch(&self) -> ConfigEpoch {
        self.pair.read().revision.epoch
    }

    /// The currently published revision.
    pub fn published_revision(&self) -> ConfigRevision {
        self.pair.read().revision
    }

    /// Clone the currently published config.
    pub fn snapshot(&self) -> Config {
        self.pair.read().config.clone()
    }

    /// Allocate the next publication identity, checking
    /// representability. Call before any irreversible persistence: an
    /// exhausted epoch must fail before disk state can change, not after.
    pub fn next_revision(&self) -> Result<ConfigRevision, LiveConfigError> {
        let current = self.pair.read().revision;
        // Checked advancement, never wrapping: a wrapped sequence would
        // silently alias an earlier publication of the same epoch.
        let sequence = current
            .sequence
            .checked_add(1)
            .ok_or(LiveConfigError::RevisionExhausted)?;
        Ok(ConfigRevision {
            epoch: current.epoch,
            sequence,
        })
    }

    /// Install `config` as the published pair under exactly `revision`.
    ///
    /// `revision` must be the successor of the currently published
    /// revision within the same epoch; anything else (stale, repeated, or
    /// cross-epoch) is refused with the published pair unchanged. The
    /// write lock is held only for the pair install — never across
    /// persistence I/O, which the caller performs between allocation and
    /// this call.
    pub fn publish(
        &self,
        revision: ConfigRevision,
        config: Config,
    ) -> Result<ConfigRevision, LiveConfigError> {
        let mut pair = self.pair.write();
        // Checked successor comparison: past `u64::MAX` no successor exists,
        // so the storage contract itself rejects a wrapping publication
        // identity (and `next_revision` already refuses to allocate one).
        let is_successor = pair.revision.sequence.checked_add(1) == Some(revision.sequence);
        if revision.epoch != pair.revision.epoch || !is_successor {
            return Err(LiveConfigError::NotSuccessor {
                allocated: revision,
                current: pair.revision,
            });
        }
        pair.config = config;
        pair.revision = revision;
        drop(pair);
        self.changes.send_replace(());
        Ok(revision)
    }
}

/// Read-only live config facade.
///
/// Clones share the same canonical storage. The handle dereferences to
/// the published [`Config`] for the duration of one short read guard and
/// can also report the paired [`ConfigRevision`] under that same guard;
/// it exposes no write path and never hands out a writable `Arc`.
#[derive(Clone)]
pub struct LiveConfigHandle {
    pair: Arc<RwLock<PublishedPair>>,
    changes: watch::Receiver<()>,
}

impl LiveConfigHandle {
    /// Wait for a revision other than `observed`. Changes can coalesce. Read
    /// the canonical pair again before acting on the wake-up. Returns `None`
    /// when all writers have gone away and the last revision was already seen.
    pub async fn changed_since(&self, observed: ConfigRevision) -> Option<ConfigRevision> {
        // Subscribe before reading so even a publication between the read
        // and the first await is seen. No read guard crosses the await.
        let mut changes = self.changes.clone();
        changes.mark_unchanged();
        loop {
            let current = self.revision();
            if current != observed {
                return Some(current);
            }
            changes.changed().await.ok()?;
        }
    }

    /// Whether two handles observe the same canonical storage (same
    /// authority generation). Diagnostics and identity tests only; it
    /// says nothing about publication recency.
    pub fn same_storage(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.pair, &other.pair)
    }

    /// One short paired read of the published config.
    pub fn read(&self) -> LiveConfigReadGuard<'_> {
        LiveConfigReadGuard {
            guard: self.pair.read(),
        }
    }

    /// Nonblocking read for consumers such as the log writer that must
    /// continue draining while a publisher is queued. Retry on the next event.
    pub fn try_read(&self) -> Option<LiveConfigReadGuard<'_>> {
        self.pair
            .try_read()
            .map(|guard| LiveConfigReadGuard { guard })
    }

    /// Re-enter a short config read while this thread already holds an effect
    /// read guard. A queued publisher must not block this nested read behind
    /// the outer guard it is waiting for. Never retain it across an await.
    pub fn read_recursive(&self) -> LiveConfigReadGuard<'_> {
        LiveConfigReadGuard {
            guard: self.pair.read_recursive(),
        }
    }

    /// Clone the currently published config.
    pub fn snapshot(&self) -> Config {
        self.pair.read().config.clone()
    }

    /// Clone the published config together with its revision, observed
    /// as one pair.
    pub fn snapshot_with_revision(&self) -> (Config, ConfigRevision) {
        let pair = self.pair.read();
        (pair.config.clone(), pair.revision)
    }

    /// The currently published revision.
    pub fn revision(&self) -> ConfigRevision {
        self.pair.read().revision
    }
}

/// Short-lived paired read of the published config and its revision.
///
/// Dereferences to [`Config`] so ordinary read sites keep their shape.
/// The guard is a `parking_lot` read guard: it is `!Send` and must never
/// be held across an `.await` — clone out what crosses an async
/// boundary.
pub struct LiveConfigReadGuard<'a> {
    guard: parking_lot::RwLockReadGuard<'a, PublishedPair>,
}

impl std::ops::Deref for LiveConfigReadGuard<'_> {
    type Target = Config;

    fn deref(&self) -> &Config {
        &self.guard.config
    }
}

impl AsRef<Config> for LiveConfigReadGuard<'_> {
    fn as_ref(&self) -> &Config {
        &self.guard.config
    }
}

impl LiveConfigReadGuard<'_> {
    /// The revision of the config this guard exposes, observed under the
    /// same lock acquisition as the config itself.
    pub fn revision(&self) -> ConfigRevision {
        self.guard.revision
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Wakes(AtomicUsize);

    impl std::task::Wake for Wakes {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[tokio::test]
    async fn changed_since_wakes_all_readers_and_coalesces_without_missing_a_publication() {
        let live = LiveConfig::new(Config::default());
        let reader = live.handle();
        let initial = reader.revision();
        let mut waiting = std::pin::pin!(reader.changed_since(initial));
        let mut second_reader = std::pin::pin!(reader.changed_since(initial));
        // Each reader has its own waker, because polling by hand would find a
        // publication that woke nobody.
        let wakes: [Arc<Wakes>; 2] = Default::default();
        let wakers = wakes.clone().map(std::task::Waker::from);
        let woken = || {
            wakes
                .each_ref()
                .map(|count| count.0.load(Ordering::Relaxed) > 0)
        };
        let mut cx = std::task::Context::from_waker(&wakers[0]);
        let mut second_cx = std::task::Context::from_waker(&wakers[1]);
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert!(second_reader.as_mut().poll(&mut second_cx).is_pending());
        assert!(live.publish(initial, Config::default()).is_err());
        assert_eq!(woken(), [false, false], "a refused publication is silent");
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        live.publish(live.next_revision().unwrap(), config_with_agent("alpha"))
            .unwrap();
        assert_eq!(woken(), [true, true]);
        let last = live.next_revision().unwrap();
        live.publish(last, config_with_agent("beta")).unwrap();
        assert_eq!(
            waiting.as_mut().poll(&mut cx),
            std::task::Poll::Ready(Some(last))
        );
        assert_eq!(
            second_reader.as_mut().poll(&mut second_cx),
            std::task::Poll::Ready(Some(last))
        );
        assert_eq!(reader.changed_since(initial).await, Some(last));
        assert!(reader.read().agents.contains_key("beta"));
        drop(live);
        assert_eq!(reader.changed_since(initial).await, Some(last));
        assert_eq!(reader.changed_since(last).await, None);
    }

    #[test]
    fn live_lookup_does_not_wait_on_a_publication() {
        let live = LiveConfig::new(Config::default());
        let handle = live.handle();
        let write = live.pair.write();
        assert!(handle.try_read().is_none());
        drop(write);
        assert_eq!(
            handle.try_read().unwrap().revision(),
            live.published_revision()
        );
    }

    #[test]
    fn config_application_revision_getters_project_the_published_identity() {
        let live = LiveConfig::new(Config::default());
        let initial = live.published_revision();
        assert_eq!(initial.epoch(), live.epoch());
        assert_eq!(initial.sequence(), 0);
        assert_eq!(initial.epoch().to_string(), live.epoch().0.to_string());

        let next = live.next_revision().unwrap();
        live.publish(next, Config::default()).unwrap();
        assert_eq!(next.epoch(), initial.epoch());
        assert_eq!(next.sequence(), 1);
    }

    fn config_with_agent(alias: &str) -> Config {
        let mut config = Config::default();
        config.agents.insert(alias.to_string(), Default::default());
        config
    }

    #[test]
    fn fresh_storage_gets_a_fresh_epoch_and_zero_sequence() {
        let a = LiveConfig::new(Config::default());
        let b = LiveConfig::new(Config::default());
        let revision_a = a.published_revision();
        let revision_b = b.published_revision();

        assert!(!revision_a.same_epoch(&revision_b));
        assert_eq!(a.epoch(), revision_a.epoch);
    }

    #[test]
    fn clones_share_storage_epoch_and_publications() {
        let live = LiveConfig::new(config_with_agent("alpha"));
        let cloned = live.clone();
        let handle = live.handle();

        assert!(handle.same_storage(&cloned.handle()));
        assert_eq!(live.epoch(), cloned.epoch());
        let next = live.next_revision().unwrap();
        live.publish(next, config_with_agent("beta")).unwrap();
        assert_eq!(cloned.published_revision(), next);
        assert_eq!(handle.snapshot().agents.len(), 1);
        assert!(handle.snapshot().agents.contains_key("beta"));
    }

    #[test]
    fn recursive_read_finishes_while_publication_waits_for_effect_read() {
        let live = LiveConfig::new(config_with_agent("alpha"));
        let handle = live.handle();
        let revision = live.next_revision().unwrap();
        let held = handle.read();
        let writer_live = live.clone();
        let writer = std::thread::spawn(move || {
            writer_live
                .publish(revision, config_with_agent("beta"))
                .unwrap();
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while live.pair.try_read().is_some() && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        let queued = live.pair.try_read().is_none();
        let (sent, received) = std::sync::mpsc::channel();
        let reader_handle = handle.clone();
        let reader = std::thread::spawn(move || {
            let nested = reader_handle.read_recursive();
            sent.send(nested.agents.contains_key("alpha")).unwrap();
        });
        let captured = received.recv_timeout(std::time::Duration::from_secs(2));
        drop(held);
        writer.join().unwrap();
        reader.join().unwrap();
        assert!(queued, "the publisher reached the real config write lock");
        assert!(captured.expect("recursive read must not wait behind the effect guard"));
        assert!(handle.read().agents.contains_key("beta"));
    }

    #[test]
    fn publication_requires_the_exact_allocated_successor() {
        let live = LiveConfig::new(Config::default());
        // `next_revision` observes the published pair without mutating it,
        // so every allocation before a publication describes the same
        // successor.
        let first = live.next_revision().unwrap();
        let first_again = live.next_revision().unwrap();
        assert_eq!(first, first_again);

        // The allocated successor publishes exactly once; repeating it is
        // refused as a stale publication.
        live.publish(first, config_with_agent("alpha")).unwrap();
        assert!(matches!(
            live.publish(first_again, Config::default()),
            Err(LiveConfigError::NotSuccessor { .. })
        ));

        // After that publication, the next allocation is the new successor;
        // the previous one is now stale.
        let second = live.next_revision().unwrap();
        assert!(second.succeeds_within_epoch(&first));
        assert!(matches!(
            live.publish(first, Config::default()),
            Err(LiveConfigError::NotSuccessor { .. })
        ));
        live.publish(second, config_with_agent("beta")).unwrap();
        assert!(live.snapshot().agents.contains_key("beta"));
    }

    #[test]
    fn publication_from_another_epoch_is_refused() {
        let live = LiveConfig::new(Config::default());
        let foreign = LiveConfig::new(Config::default());
        let foreign_next = foreign.next_revision().unwrap();

        assert!(matches!(
            live.publish(foreign_next, Config::default()),
            Err(LiveConfigError::NotSuccessor { .. })
        ));
    }

    #[test]
    fn exhausted_epoch_refuses_allocation_before_persistence() {
        let live = LiveConfig::new(Config::default());
        {
            let mut pair = live.pair.write();
            pair.revision.sequence = u64::MAX;
        }

        assert!(matches!(
            live.next_revision(),
            Err(LiveConfigError::RevisionExhausted)
        ));
        // With no representable successor, the storage contract also
        // refuses any publication attempt outright — wraparound cannot
        // alias an earlier identity of this epoch.
        let phantom = ConfigRevision {
            epoch: live.epoch(),
            sequence: 0,
        };
        assert!(matches!(
            live.publish(phantom, Config::default()),
            Err(LiveConfigError::NotSuccessor { .. })
        ));
        // The exhausted pair stays published and readable.
        assert_eq!(live.published_revision().sequence, u64::MAX);
    }

    #[test]
    fn cross_epoch_sequences_are_never_ordered() {
        let a = LiveConfig::new(Config::default());
        let b = LiveConfig::new(Config::default());
        // Two fresh storages publish their initial revisions: equal
        // sequence numbers by construction, different epochs.
        let a_initial = a.published_revision();
        let b_initial = b.published_revision();
        let a_next = a.next_revision().unwrap();
        a.publish(a_next, Config::default()).unwrap();

        assert!(!a_initial.same_epoch(&b_initial));
        assert!(!a_initial.succeeds_within_epoch(&b_initial));
        assert!(!b_initial.succeeds_within_epoch(&a_initial));
        // Advancing within one epoch orders only that epoch's revisions.
        assert!(a_next.succeeds_within_epoch(&a_initial));
        assert!(!a_next.succeeds_within_epoch(&b_initial));
    }

    #[test]
    fn read_guard_pairs_config_with_its_revision() {
        let live = LiveConfig::new(config_with_agent("alpha"));
        let handle = live.handle();
        let next = live.next_revision().unwrap();
        live.publish(next, config_with_agent("beta")).unwrap();

        let guard = handle.read();
        assert!(guard.agents.contains_key("beta"));
        assert_eq!(guard.revision(), next);
        // The revision observed under the guard matches the snapshot pair.
        let (config, revision) = handle.snapshot_with_revision();
        assert_eq!(revision, guard.revision());
        assert!(config.agents.contains_key("beta"));
    }
}
