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

        // If `key` is not currently tracked and the table is at capacity, sweep
        // expired entries and refuse with a retryable error rather than admitting
        // an attempt whose accounting would have to be dropped.
        if !inner.attempts.contains_key(key)
            && !inner.lockouts.contains_key(key)
            && Self::tracked_key_count(&inner) >= self.max_tracked_keys
        {
            Self::force_sweep(&mut inner, now);
            if Self::tracked_key_count(&inner) >= self.max_tracked_keys {
                let retry_after = Self::earliest_expiry_secs(&inner, now).max(1);
                return Err(RateLimitError {
                    retry_after_secs: retry_after,
                });
            }
        }

        Ok(())
    }

    /// Record a new authentication attempt for `key`.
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
        }
        // Only insert a brand-new key if capacity permits; keys already admitted
        // before saturation are always accounted for.
        if !inner.attempts.contains_key(key)
            && !inner.lockouts.contains_key(key)
            && Self::tracked_key_count(&inner) >= self.max_tracked_keys
        {
            return;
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

    fn earliest_expiry_secs(inner: &Inner, now: Instant) -> u64 {
        let earliest_lockout = inner
            .lockouts
            .values()
            .map(|locked_at| LOCKOUT_SECS.saturating_sub(now.duration_since(*locked_at).as_secs()))
            .min();
        let earliest_attempt = inner
            .attempts
            .iter()
            .filter(|(k, _)| !inner.lockouts.contains_key(*k))
            .filter_map(|(_, ts)| ts.last())
            .map(|last| WINDOW_SECS.saturating_sub(now.duration_since(*last).as_secs()))
            .min();
        match (earliest_lockout, earliest_attempt) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => WINDOW_SECS,
        }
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
    fn saturation_refuses_new_keys_until_expiry_then_recovers() {
        let limiter = AuthRateLimiter::with_max_keys(2);
        let t0 = Instant::now();

        // Fill capacity with two distinct keys.
        assert!(limiter.check_rate_limit_at("203.0.113.1", t0).is_ok());
        limiter.record_attempt_at("203.0.113.1", t0);
        assert!(limiter.check_rate_limit_at("203.0.113.2", t0).is_ok());
        limiter.record_attempt_at("203.0.113.2", t0);

        // Already-tracked keys remain admitted and accounted for while below MAX_ATTEMPTS.
        assert!(limiter.check_rate_limit_at("203.0.113.1", t0).is_ok());
        limiter.record_attempt_at("203.0.113.1", t0);

        // A third unseen key is refused before auth with a retryable backoff rather
        // than being admitted without accounting.
        let err = limiter
            .check_rate_limit_at("203.0.113.3", t0)
            .expect_err("saturated table must refuse new keys");
        assert!(err.retry_after_secs > 0 && err.retry_after_secs <= WINDOW_SECS);

        // Once the attempt window expires, sweeping frees capacity and normal service resumes.
        let after_window = t0 + Duration::from_secs(WINDOW_SECS + 1);
        assert!(
            limiter
                .check_rate_limit_at("203.0.113.3", after_window)
                .is_ok()
        );
        limiter.record_attempt_at("203.0.113.3", after_window);
        assert!(
            limiter
                .check_rate_limit_at("203.0.113.4", after_window)
                .is_ok()
        );
    }
}
