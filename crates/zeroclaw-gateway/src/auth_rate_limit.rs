//! Sliding-window rate limiter for authentication attempts.
//!
//! Three ledgers are built from it, each with the thresholds below and the
//! loopback exemption, and each counting on its own so a lockout earned on
//! one surface never reaches another: `AppState::auth_limiter` for pairing
//! and webhook auth, the enrollment relay's own in
//! `api_oidc::OidcEnrollmentState`, and the config route group's bearer
//! ledger in `principal_gate::BearerVerificationLimits`.

use parking_lot::Mutex;
use std::collections::HashMap;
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
    last_sweep: Instant,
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
                last_sweep: Instant::now(),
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
        if Self::is_loopback(key) {
            return Ok(());
        }

        let mut inner = self.inner.lock();
        Self::maybe_sweep(&mut inner, now);

        // Check active lockout first.
        if let Some(&locked_at) = inner.lockouts.get(key) {
            let elapsed = now.duration_since(locked_at).as_secs();
            if elapsed < LOCKOUT_SECS {
                return Err(RateLimitError {
                    retry_after_secs: LOCKOUT_SECS - elapsed,
                });
            }
            // Lockout expired — remove it and let the attempt through.
            inner.lockouts.remove(key);
            inner.attempts.remove(key);
        }

        // Prune old timestamps for this key.
        let window = Duration::from_secs(WINDOW_SECS);
        if let Some(timestamps) = inner.attempts.get_mut(key) {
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
            }
        }

        Ok(())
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
                    inner.attempts.remove(&evict_key);
                } else {
                    // Every tracked slot is an active lockout; keep lockouts sticky
                    // rather than evicting them or growing memory unboundedly.
                    return;
                }
            }
        }
        let entries = inner.attempts.entry(key.to_owned()).or_default();
        if entries.len() <= (MAX_ATTEMPTS as usize).saturating_mul(2) {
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
        if let Some(&locked_at) = inner.lockouts.get(key) {
            return now.duration_since(locked_at).as_secs() < LOCKOUT_SECS;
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

        // The locked-out attacker remains sticky while the stalest non-locked-out key was evicted.
        assert!(limiter.check_rate_limit_at("203.0.113.1", t1).is_err());
        let inner = limiter.inner.lock();
        assert!(inner.lockouts.contains_key("203.0.113.1"));
        assert!(!inner.attempts.contains_key("203.0.113.2"));
        assert!(inner.attempts.contains_key("203.0.113.3"));
        assert!(AuthRateLimiter::tracked_key_count(&inner) <= 2);
    }
}
