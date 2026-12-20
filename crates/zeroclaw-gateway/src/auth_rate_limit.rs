//! Sliding-window rate limiter for authentication attempts.
//!
//! Three ledgers are built from it, each with the thresholds below and the
//! loopback exemption, and each counting on its own so a lockout earned on
//! one surface never reaches another: `AppState::auth_limiter` for pairing
//! and webhook auth, the enrollment relay's own in
//! `api_oidc::OidcEnrollmentState`, and the config route group's bearer
//! ledger in `principal_gate::BearerVerificationLimits`.

use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::hash::BuildHasher;
use std::net::IpAddr;
use std::time::{Duration, Instant};

/// Maximum auth attempts allowed within the sliding window.
pub const MAX_ATTEMPTS: u32 = 10;
/// Sliding window duration in seconds.
pub const WINDOW_SECS: u64 = 60;
/// Lockout duration in seconds after exceeding [`MAX_ATTEMPTS`].
pub const LOCKOUT_SECS: u64 = 300;
/// How often stale entries are swept from the map.
const SWEEP_INTERVAL_SECS: u64 = 300;

/// Error returned when a client exceeds the auth rate limit.
#[derive(Debug, Clone)]
pub struct RateLimitError {
    /// Seconds until the client may retry.
    pub retry_after_secs: u64,
}

/// Returns `true` if `key` names a loopback address, which every limiter on
/// the auth surface exempts. Shared so surfaces with their own budget (the
/// OIDC enrollment relay) exempt exactly the same clients this one does.
pub(crate) fn is_loopback_key(key: &str) -> bool {
    matches!(key, "127.0.0.1" | "::1")
        || key
            .parse::<IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

/// Maximum number of distinct non-loopback client keys tracked simultaneously.
const DEFAULT_MAX_TRACKED_KEYS: usize = 10_000;
/// Bounded per-key fingerprinted history retained across ordinary evictions so
/// an evicted client's unexpired failures remain accounted for without ever
/// imposing a cooldown on unrelated zero-failure clients.
const EVICTED_HISTORY_MAX_KEYS: usize = 1024;
const OVERFLOW_SHARDS: usize = 32;
type OverflowWindows = [[VecDeque<Instant>; OVERFLOW_SHARDS]; 2];

/// Per-IP auth attempt tracker with sliding window and lockout.
#[derive(Debug)]
pub struct AuthRateLimiter {
    inner: Mutex<Inner>,
    max_tracked_keys: usize,
}

#[derive(Debug)]
struct Inner {
    /// Key = IP string, value = timestamps of recent attempts.
    attempts: HashMap<String, Vec<Instant>>,
    /// Key = IP string, value = instant when lockout was triggered.
    lockouts: HashMap<String, Instant>,
    /// Bounded 64-bit fingerprinted history of unexpired failures from
    /// ordinarily evicted keys (`attempts` -> `evicted`). Keyed by full 64-bit
    /// process-randomized hash so eviction churn never penalizes unrelated
    /// zero-failure clients.
    evicted: HashMap<u64, Vec<Instant>>,
    /// A retained failure history can become a hard cooldown even when no
    /// exact slot is free. Each such cooldown consumes the slot released from
    /// `evicted` and is keyed by the full client identity until it expires.
    retained_lockouts: HashMap<String, Instant>,
    last_sweep: Instant,
    // Allocated only if every exact slot is locked. Each bank counts failures
    // by a separate part of the process-randomized key hash. An unseen client
    // shares a cooldown only when both of its windows are exhausted.
    overflow: Option<Box<OverflowWindows>>,
}

impl AuthRateLimiter {
    pub fn new() -> Self {
        Self::with_max_keys(DEFAULT_MAX_TRACKED_KEYS)
    }

    pub(crate) fn with_max_keys(max_tracked_keys: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                attempts: HashMap::new(),
                lockouts: HashMap::new(),
                evicted: HashMap::new(),
                retained_lockouts: HashMap::new(),
                last_sweep: Instant::now(),
                overflow: None,
            }),
            max_tracked_keys: max_tracked_keys.max(1),
        }
    }

    /// Returns `true` if the given IP is a loopback address (exempt from limiting).
    fn is_loopback(key: &str) -> bool {
        is_loopback_key(key)
    }

    /// Check whether the client identified by `key` is allowed to attempt auth.
    /// Does **not** record a new attempt — call `record_attempt` after
    /// verifying the attempt actually happened (regardless of success/failure).
    pub fn check_rate_limit(&self, key: &str) -> Result<(), RateLimitError> {
        self.check_rate_limit_at(key, Instant::now())
    }

    fn check_rate_limit_at(&self, key: &str, now: Instant) -> Result<(), RateLimitError> {
        self.check_budgets_at(key, now)?.map_or(Ok(()), Err)
    }

    /// An exact lockout denies admission. A shared cooldown may be cleared by
    /// a locally verified native bearer on routes that support it.
    fn check_budgets_at(
        &self,
        key: &str,
        now: Instant,
    ) -> Result<Option<RateLimitError>, RateLimitError> {
        if Self::is_loopback(key) {
            return Ok(None);
        }

        let mut inner = self.inner.lock();
        Self::maybe_sweep(&mut inner, now);

        // Check active lockout first.
        if let Some(locked_at) = inner.locked_at(key) {
            let elapsed = now.saturating_duration_since(locked_at).as_secs();
            if elapsed < LOCKOUT_SECS {
                return Err(RateLimitError {
                    retry_after_secs: LOCKOUT_SECS - elapsed,
                });
            }
            // Lockout expired — remove it and let the attempt through.
            inner.lockouts.remove(key);
            inner.retained_lockouts.remove(key);
            inner.attempts.remove(key);
        }

        // Prune old timestamps for this key and combine with any unexpired
        // per-key failures retained in `evicted` after an earlier eviction.
        let window = Duration::from_secs(WINDOW_SECS);
        let exact_count = if let Some(timestamps) = inner.attempts.get_mut(key) {
            timestamps.retain(|t| now.duration_since(*t) < window);
            if timestamps.len() >= MAX_ATTEMPTS as usize {
                // Trigger lockout.
                inner.lockouts.insert(key.to_owned(), now);
                return Err(RateLimitError {
                    retry_after_secs: LOCKOUT_SECS,
                });
            }
            if timestamps.is_empty() {
                inner.attempts.remove(key);
                0
            } else {
                timestamps.len()
            }
        } else {
            0
        };

        let fp = inner.key_fingerprint(key);
        let evicted_count = if let Some(timestamps) = inner.evicted.get_mut(&fp) {
            timestamps.retain(|t| now.saturating_duration_since(*t) < window);
            if timestamps.is_empty() {
                inner.evicted.remove(&fp);
                0
            } else {
                timestamps.len()
            }
        } else {
            0
        };

        if exact_count + evicted_count >= MAX_ATTEMPTS as usize {
            if exact_count > 0 || Self::tracked_key_count(&inner) < self.max_tracked_keys {
                inner.lockouts.insert(key.to_owned(), now);
            } else {
                // This threshold includes an evicted history, so it already
                // owns one slot in the retention budget. Transfer that slot
                // under the mutex before retiring its failure history.
                inner.retained_lockouts.insert(key.to_owned(), now);
            }
            inner.evicted.remove(&fp);
            return Err(RateLimitError {
                retry_after_secs: LOCKOUT_SECS,
            });
        }

        // Shared overflow windows are ONLY populated when every exact slot holds
        // an active lockout, and ONLY apply to untracked keys (never penalizing
        // keys already tracked in `attempts` or during ordinary eviction churn).
        if exact_count == 0
            && let Some(wait) = inner.overflow_wait(key, now)
        {
            return Ok(Some(RateLimitError {
                retry_after_secs: wait,
            }));
        }
        Ok(None)
    }

    /// Existing native bearer credentials can establish their identity locally
    /// during a shared overload. Never waive an exact per-client lockout.
    pub(crate) fn check_paired_bearer(
        &self,
        key: &str,
        verify: impl FnOnce() -> bool,
    ) -> Result<bool, RateLimitError> {
        let shared = self.check_budgets_at(key, Instant::now())?;
        let verified = verify();
        if !verified && let Some(cooldown) = shared {
            return Err(cooldown);
        }
        Ok(verified)
    }

    /// Record a new authentication attempt for `key`.
    ///
    /// Keeps memory bounded to `max_tracked_keys` without locking out unseen
    /// remote clients: when full, sweeps expired entries and evicts the stalest
    /// non-locked-out key (keeping active lockouts sticky so attackers cannot
    /// evict their own lockout).
    pub fn record_attempt(&self, key: &str) {
        self.record_attempt_at(key, Instant::now());
    }

    fn record_attempt_at(&self, key: &str, now: Instant) {
        if Self::is_loopback(key) {
            return;
        }

        let mut inner = self.inner.lock();
        Self::maybe_sweep(&mut inner, now);
        if let Some(&started) = inner.retained_lockouts.get(key) {
            if now.saturating_duration_since(started) < Duration::from_secs(LOCKOUT_SECS) {
                return;
            }
            inner.retained_lockouts.remove(key);
        }

        if !inner.attempts.contains_key(key)
            && !inner.lockouts.contains_key(key)
            && Self::tracked_key_count(&inner) >= self.max_tracked_keys
        {
            Self::force_sweep(&mut inner, now);
            if Self::tracked_key_count(&inner) >= self.max_tracked_keys {
                if let Some(evict_key) = inner
                    .attempts
                    .iter()
                    .filter(|(k, _)| !inner.lockouts.contains_key(*k))
                    .min_by_key(|(_, ts)| ts.last().copied())
                    .map(|(k, _)| k.clone())
                {
                    if let Some(evicted_ts) = inner.attempts.remove(&evict_key) {
                        // Retain unexpired per-key failures in the bounded fingerprinted
                        // `evicted` cache (NOT the shared all-locked overflow shards),
                        // so ordinary eviction preserves this client's failure history
                        // without ever imposing a cooldown on unrelated zero-failure clients.
                        inner.retain_evicted_failures(&evict_key, evicted_ts, now);
                    }
                } else {
                    // Every tracked slot is an active lockout; keep lockouts sticky
                    // rather than evicting them or growing memory unboundedly.
                    inner.record_overflow(key, now);
                    return;
                }
            }
        }
        // Rehydrate any unexpired per-key failures if this key was previously
        // evicted so its full active window is contiguous in `attempts`.
        let fp = inner.key_fingerprint(key);
        let restored = inner.evicted.remove(&fp).unwrap_or_default();
        let entries = inner.attempts.entry(key.to_owned()).or_default();
        let window = Duration::from_secs(WINDOW_SECS);
        let cap = (MAX_ATTEMPTS as usize).saturating_mul(2);
        for ts in restored {
            if now.saturating_duration_since(ts) < window && entries.len() < cap {
                entries.push(ts);
            }
        }
        if entries.len() <= cap {
            entries.push(now);
        }
    }

    fn tracked_key_count(inner: &Inner) -> usize {
        let extra_lockouts = inner
            .lockouts
            .keys()
            .filter(|k| !inner.attempts.contains_key(*k))
            .count();
        inner.attempts.len() + extra_lockouts
    }

    /// Check whether `key` is currently locked out, without recording anything.
    pub fn is_locked_out(&self, key: &str) -> bool {
        if Self::is_loopback(key) {
            return false;
        }

        let now = Instant::now();
        let inner = self.inner.lock();
        if let Some(locked_at) = inner.locked_at(key) {
            return now.saturating_duration_since(locked_at).as_secs() < LOCKOUT_SECS;
        }
        false
    }

    /// Periodically purge entries older than [`LOCKOUT_SECS`] to bound memory.
    fn maybe_sweep(inner: &mut Inner, now: Instant) {
        if now.duration_since(inner.last_sweep) < Duration::from_secs(SWEEP_INTERVAL_SECS) {
            return;
        }
        Self::force_sweep(inner, now);
    }

    fn force_sweep(inner: &mut Inner, now: Instant) {
        inner.last_sweep = now;

        let lockout_dur = Duration::from_secs(LOCKOUT_SECS);
        let window_dur = Duration::from_secs(WINDOW_SECS);

        inner
            .lockouts
            .retain(|_, locked_at| now.duration_since(*locked_at) < lockout_dur);

        inner.attempts.retain(|_, timestamps| {
            timestamps.retain(|t| now.duration_since(*t) < window_dur);
            !timestamps.is_empty()
        });

        inner.prune_retained(now);
    }
}

impl Inner {
    fn key_fingerprint(&self, key: &str) -> u64 {
        self.attempts.hasher().hash_one(key)
    }

    fn locked_at(&self, key: &str) -> Option<Instant> {
        self.lockouts
            .get(key)
            .or_else(|| self.retained_lockouts.get(key))
            .copied()
    }

    fn retained_count(&self) -> usize {
        self.evicted.len() + self.retained_lockouts.len()
    }

    fn prune_retained(&mut self, now: Instant) {
        self.retained_lockouts.retain(|_, started| {
            now.saturating_duration_since(*started) < Duration::from_secs(LOCKOUT_SECS)
        });
        self.evicted.retain(|_, times| {
            times.retain(|t| now.saturating_duration_since(*t) < Duration::from_secs(WINDOW_SECS));
            !times.is_empty()
        });
    }

    fn retain_evicted_failures(&mut self, key: &str, timestamps: Vec<Instant>, now: Instant) {
        let window_dur = Duration::from_secs(WINDOW_SECS);
        let active: Vec<Instant> = timestamps
            .into_iter()
            .filter(|t| now.saturating_duration_since(*t) < window_dur)
            .collect();
        if active.is_empty() {
            return;
        }
        let fp = self.key_fingerprint(key);
        if !self.evicted.contains_key(&fp) && self.retained_count() >= EVICTED_HISTORY_MAX_KEYS {
            // Sweep expired entries first; if still at cap, evict the entry with
            // the fewest/oldest failures so multi-failure clients stay prioritized.
            self.prune_retained(now);
            if self.retained_count() >= EVICTED_HISTORY_MAX_KEYS {
                let Some((&drop_fp, failures)) = self
                    .evicted
                    .iter()
                    .min_by_key(|(_, ts)| (ts.len(), ts.last().copied()))
                else {
                    // Only active cooldowns remain. Keep their promised expiries.
                    return;
                };
                if active.len() < failures.len() {
                    return;
                }
                self.evicted.remove(&drop_fp);
            }
        }
        let entry = self.evicted.entry(fp).or_default();
        let cap = (MAX_ATTEMPTS as usize).saturating_mul(2);
        for ts in active {
            if entry.len() < cap {
                entry.push(ts);
            }
        }
    }

    fn overflow_slots(&self, key: &str) -> [usize; 2] {
        let hash = self.key_fingerprint(key);
        [
            hash as usize % OVERFLOW_SHARDS,
            (hash >> 32) as usize % OVERFLOW_SHARDS,
        ]
    }

    fn record_overflow(&mut self, key: &str, now: Instant) {
        let slots = self.overflow_slots(key);
        let banks = self.overflow.get_or_insert_with(Default::default);
        for (bank, slot) in banks.iter_mut().zip(slots) {
            let window = &mut bank[slot];
            if window.len() == MAX_ATTEMPTS as usize {
                window.pop_front();
            }
            window.push_back(now);
        }
    }

    fn overflow_wait(&self, key: &str, now: Instant) -> Option<u64> {
        let banks = self.overflow.as_ref()?;
        let mut retry = WINDOW_SECS;
        for (bank, slot) in banks.iter().zip(self.overflow_slots(key)) {
            let window = &bank[slot];
            if window.len() < MAX_ATTEMPTS as usize {
                return None;
            }
            let elapsed = now
                .saturating_duration_since(*window.iter().min()?)
                .as_secs();
            if elapsed >= WINDOW_SECS {
                return None;
            }
            retry = retry.min(WINDOW_SECS - elapsed);
        }
        Some(retry.max(1))
    }
}

impl Default for AuthRateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_is_exempt() {
        let limiter = AuthRateLimiter::new();
        for _ in 0..20 {
            assert!(limiter.check_rate_limit("127.0.0.1").is_ok());
            limiter.record_attempt("127.0.0.1");
        }
        assert!(!limiter.is_locked_out("127.0.0.1"));

        for _ in 0..20 {
            assert!(limiter.check_rate_limit("::1").is_ok());
            limiter.record_attempt("::1");
        }
    }

    #[test]
    fn lockout_after_max_attempts() {
        let limiter = AuthRateLimiter::new();
        let key = "192.168.1.100";

        for _ in 0..MAX_ATTEMPTS {
            assert!(limiter.check_rate_limit(key).is_ok());
            limiter.record_attempt(key);
        }

        // Next check should fail — lockout triggered.
        let err = limiter.check_rate_limit(key).unwrap_err();
        assert!(err.retry_after_secs > 0);
        assert!(limiter.is_locked_out(key));
    }

    #[test]
    fn under_limit_is_ok() {
        let limiter = AuthRateLimiter::new();
        let key = "10.0.0.1";

        for _ in 0..(MAX_ATTEMPTS - 1) {
            assert!(limiter.check_rate_limit(key).is_ok());
            limiter.record_attempt(key);
        }
        // Still under the limit.
        assert!(limiter.check_rate_limit(key).is_ok());
    }

    #[test]
    fn loopback_detection_covers_parsed_addresses() {
        let limiter = AuthRateLimiter::new();
        // Not the literal "127.0.0.1", but still loopback (127.0.0.0/8) — exempt.
        for _ in 0..(MAX_ATTEMPTS + 5) {
            assert!(limiter.check_rate_limit("127.0.0.5").is_ok());
            limiter.record_attempt("127.0.0.5");
        }
        assert!(!limiter.is_locked_out("127.0.0.5"));

        // A non-loopback address is rate-limited as usual.
        let key = "203.0.113.7";
        for _ in 0..MAX_ATTEMPTS {
            let _ = limiter.check_rate_limit(key);
            limiter.record_attempt(key);
        }
        assert!(limiter.check_rate_limit(key).is_err());
    }

    #[test]
    fn unknown_key_is_not_locked_out() {
        let limiter = AuthRateLimiter::new();
        assert!(!limiter.is_locked_out("198.51.100.1"));
        // A fresh key passes the check without any recorded attempts.
        assert!(limiter.check_rate_limit("198.51.100.1").is_ok());
    }

    #[test]
    fn lockout_retry_after_is_the_full_lockout_window() {
        let limiter = AuthRateLimiter::new();
        let key = "192.0.2.50";
        for _ in 0..MAX_ATTEMPTS {
            let _ = limiter.check_rate_limit(key);
            limiter.record_attempt(key);
        }
        let err = limiter.check_rate_limit(key).unwrap_err();
        // The triggering check sets retry_after to the full lockout window.
        assert_eq!(err.retry_after_secs, LOCKOUT_SECS);
    }

    #[test]
    fn full_lockout_table_accounts_for_overflow_and_accepts_verified_bearers() {
        let limiter = AuthRateLimiter::with_max_keys(1);
        let now = Instant::now();
        for _ in 0..MAX_ATTEMPTS {
            limiter.record_attempt_at("first", now);
        }
        assert!(limiter.check_rate_limit_at("first", now).is_err());
        assert!(limiter.check_rate_limit_at("second", now).is_ok());
        for _ in 0..MAX_ATTEMPTS {
            limiter.record_attempt_at("second", now);
        }
        assert!(limiter.check_paired_bearer("second", || false).is_err());
        assert!(limiter.check_paired_bearer("second", || true).unwrap());
        assert!(
            limiter
                .check_paired_bearer("first", || panic!(
                    "exact lockout must precede verification"
                ))
                .is_err()
        );
        let after_window = now + Duration::from_secs(WINDOW_SECS);
        assert!(limiter.check_rate_limit_at("second", after_window).is_ok());
        assert!(limiter.check_rate_limit_at("first", after_window).is_err());
        assert_eq!(AuthRateLimiter::tracked_key_count(&limiter.inner.lock()), 1);
    }

    #[test]
    fn retained_cooldown_lasts_until_advertised_expiry_at_capacity() {
        let limiter = AuthRateLimiter::with_max_keys(1);
        let now = Instant::now();
        {
            let mut inner = limiter.inner.lock();
            inner.lockouts.insert("occupied".into(), now);
            inner.retain_evicted_failures("retained", vec![now; MAX_ATTEMPTS as usize], now);
        }

        let promised = limiter
            .check_rate_limit_at("retained", now)
            .unwrap_err()
            .retry_after_secs;
        assert_eq!(promised, LOCKOUT_SECS);
        assert!(limiter.is_locked_out("retained"));
        assert_eq!(limiter.inner.lock().retained_count(), 1);
        assert!(
            limiter
                .check_paired_bearer("retained", || panic!(
                    "hard cooldown must precede verification"
                ))
                .is_err()
        );
        limiter.record_attempt_at("retained", now);
        let later = now + Duration::from_secs(WINDOW_SECS + 1);
        AuthRateLimiter::force_sweep(&mut limiter.inner.lock(), later);
        assert_eq!(
            limiter
                .check_rate_limit_at("retained", later)
                .unwrap_err()
                .retry_after_secs,
            promised - WINDOW_SECS - 1
        );
        assert!(limiter.check_rate_limit_at("fresh", later).is_ok());
        assert!(limiter.check_rate_limit_at("occupied", later).is_err());
        assert_eq!(
            limiter
                .check_rate_limit_at("retained", now + Duration::from_secs(promised - 1))
                .unwrap_err()
                .retry_after_secs,
            1
        );
        assert_eq!(AuthRateLimiter::tracked_key_count(&limiter.inner.lock()), 1);
        assert!(
            limiter
                .check_rate_limit_at("retained", now + Duration::from_secs(promised))
                .is_ok()
        );
        assert_eq!(limiter.inner.lock().retained_count(), 0);
    }

    #[test]
    fn retention_budget_protects_cooldowns_and_reclaims_expired_slots() {
        let limiter = AuthRateLimiter::with_max_keys(1);
        let now = Instant::now();
        let mut inner = limiter.inner.lock();
        for i in 0..EVICTED_HISTORY_MAX_KEYS {
            inner.retained_lockouts.insert(i.to_string(), now);
        }
        inner.retain_evicted_failures("fresh", vec![now], now);
        assert!(inner.evicted.is_empty());
        assert_eq!(inner.retained_count(), EVICTED_HISTORY_MAX_KEYS);

        let expiry = now + Duration::from_secs(LOCKOUT_SECS);
        inner.retain_evicted_failures("fresh", vec![expiry], expiry);
        assert!(inner.retained_lockouts.is_empty());
        assert_eq!(
            inner.evicted.get(&inner.key_fingerprint("fresh")),
            Some(&vec![expiry])
        );
    }

    #[test]
    fn capacity_evicts_stalest_non_locked_out_key_without_blocking_unseen_clients() {
        let limiter = AuthRateLimiter::with_max_keys(2);
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);

        // Lock out key 1 so it becomes sticky.
        for _ in 0..MAX_ATTEMPTS {
            assert!(limiter.check_rate_limit_at("203.0.113.1", t0).is_ok());
            limiter.record_attempt_at("203.0.113.1", t0);
        }
        assert!(limiter.check_rate_limit_at("203.0.113.1", t0).is_err());

        // Fill the second slot with a non-locked-out key.
        assert!(limiter.check_rate_limit_at("203.0.113.2", t0).is_ok());
        limiter.record_attempt_at("203.0.113.2", t0);

        // An unseen legitimate client is NOT globally locked out at capacity.
        assert!(limiter.check_rate_limit_at("203.0.113.3", t1).is_ok());
        limiter.record_attempt_at("203.0.113.3", t1);

        // The locked-out attacker remains sticky while the stalest non-locked-out key was evicted
        // into the per-key fingerprinted `evicted` cache (leaving shared `overflow` unallocated).
        assert!(limiter.check_rate_limit_at("203.0.113.1", t1).is_err());
        {
            let inner = limiter.inner.lock();
            assert!(inner.lockouts.contains_key("203.0.113.1"));
            assert!(!inner.attempts.contains_key("203.0.113.2"));
            assert!(inner.attempts.contains_key("203.0.113.3"));
            assert!(inner.overflow.is_none());
            assert_eq!(inner.evicted.len(), 1);
            assert!(AuthRateLimiter::tracked_key_count(&inner) <= 2);
        }

        // Key 2 already had 1 failure preserved in `evicted` before eviction; 9 more
        // failures (total = MAX_ATTEMPTS) must trigger an exact lockout without needing 10 fresh ones.
        for _ in 0..(MAX_ATTEMPTS - 1) {
            assert!(limiter.check_rate_limit_at("203.0.113.2", t1).is_ok());
            limiter.record_attempt_at("203.0.113.2", t1);
        }
        assert!(
            limiter.check_rate_limit_at("203.0.113.2", t1).is_err(),
            "evicted key's prior failure must count toward MAX_ATTEMPTS"
        );
    }

    #[test]
    fn fresh_zero_failure_clients_stay_admitted_after_heavy_eviction_churn() {
        let limiter = AuthRateLimiter::with_max_keys(8);
        let now = Instant::now();

        // Spray 2,000 distinct single-failure keys to force heavy ordinary eviction
        // churn (well past both max_tracked_keys and EVICTED_HISTORY_MAX_KEYS).
        for i in 0..2_000 {
            limiter.record_attempt_at(&format!("2001:db8::{i:x}"), now);
        }

        // Shared overflow must NOT have been allocated by ordinary eviction churn,
        // and bounded memory caps must hold.
        {
            let inner = limiter.inner.lock();
            assert!(
                inner.overflow.is_none(),
                "ordinary eviction churn must never populate shared overflow cooldowns"
            );
            assert!(AuthRateLimiter::tracked_key_count(&inner) <= 8);
            assert!(inner.evicted.len() <= EVICTED_HISTORY_MAX_KEYS);
        }

        // Fresh zero-failure legitimate clients must remain completely unaffected.
        for j in 0..64 {
            assert!(
                limiter
                    .check_rate_limit_at(&format!("198.51.100.{j}"), now)
                    .is_ok(),
                "fresh zero-failure client {j} must not be rate-limited by eviction churn"
            );
        }
    }

    #[test]
    fn concurrent_evictions_preserve_unexpired_failures_across_exact_and_overflow() {
        use std::sync::{Arc, Barrier};

        // Deterministic concurrency test: two threads race to record failures for
        // `target` (total MAX_ATTEMPTS split across threads) while a third thread
        // repeatedly causes ordinary evictions with fresh peer keys on a 1-slot table.
        // Regardless of completion order, `target` must reach MAX_ATTEMPTS and be limited.
        for _round in 0..8 {
            let limiter = Arc::new(AuthRateLimiter::with_max_keys(1));
            let barrier = Arc::new(Barrier::new(3));
            let now = Instant::now();

            let l1 = Arc::clone(&limiter);
            let b1 = Arc::clone(&barrier);
            let t1 = std::thread::spawn(move || {
                b1.wait();
                for _ in 0..(MAX_ATTEMPTS / 2) {
                    l1.record_attempt_at("203.0.113.99", now);
                }
            });

            let l2 = Arc::clone(&limiter);
            let b2 = Arc::clone(&barrier);
            let t2 = std::thread::spawn(move || {
                b2.wait();
                for _ in 0..(MAX_ATTEMPTS - MAX_ATTEMPTS / 2) {
                    l2.record_attempt_at("203.0.113.99", now);
                }
            });

            let l3 = Arc::clone(&limiter);
            let b3 = Arc::clone(&barrier);
            let t3 = std::thread::spawn(move || {
                b3.wait();
                for i in 0..16 {
                    l3.record_attempt_at(&format!("198.51.100.{i}"), now);
                }
            });

            t1.join().unwrap();
            t2.join().unwrap();
            t3.join().unwrap();

            assert!(
                limiter.check_rate_limit_at("203.0.113.99", now).is_err(),
                "target's MAX_ATTEMPTS failures must remain enforced across concurrent evictions"
            );
            assert!(
                AuthRateLimiter::tracked_key_count(&limiter.inner.lock()) <= 1,
                "exact table size must stay bounded"
            );
        }
    }
}
