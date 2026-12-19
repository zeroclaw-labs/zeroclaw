//! One-time pairing codes, device tokens and handle validation for the
//! webapp channel.
//!
//! Codes are 10 characters from an unambiguous alphabet (no 0/O/1/I), drawn
//! from the OS CSPRNG via `ring::rand`, stored only as SHA-256 and valid for
//! 15 minutes, single use. Device tokens are 32 random bytes, base64url.

use anyhow::Result;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::rand::{SecureRandom, SystemRandom};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Code alphabet without 0/O/1/I so a code survives being read aloud.
pub const CODE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

pub const CODE_LEN: usize = 10;

/// A pairing code is valid for 15 minutes.
pub const CODE_TTL_MILLIS: i64 = 15 * 60 * 1000;

/// Failed `/api/pair` attempts allowed per client IP per window.
const PAIR_MAX_FAILURES: usize = 10;

/// Sliding window for pairing rate limiting.
const PAIR_WINDOW: Duration = Duration::from_secs(10 * 60);

/// Random bytes from the OS CSPRNG.
pub fn random_bytes(len: usize) -> Result<Vec<u8>> {
    let rng = SystemRandom::new();
    let mut buf = vec![0u8; len];
    rng.fill(&mut buf)
        .map_err(|e| anyhow::Error::msg(format!("system RNG failed: {e}")))?;
    Ok(buf)
}

/// A fresh pairing code. 32 divides 256 exactly, so the byte-to-character
/// mapping below carries no modulo bias.
pub fn generate_code() -> Result<String> {
    let bytes = random_bytes(CODE_LEN)?;
    Ok(bytes
        .iter()
        .map(|b| CODE_ALPHABET[usize::from(*b) % CODE_ALPHABET.len()] as char)
        .collect())
}

/// SHA-256 of arbitrary bytes — how codes and tokens are stored.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

/// A fresh device bearer token: 32 random bytes, base64url without padding.
pub fn new_device_token() -> Result<String> {
    Ok(URL_SAFE_NO_PAD.encode(random_bytes(32)?))
}

/// The storage form of a bearer token.
pub fn token_sha256(token: &str) -> [u8; 32] {
    sha256(token.as_bytes())
}

/// A webapp user handle: `^[a-z0-9][a-z0-9_-]{0,31}$`.
pub fn valid_handle(handle: &str) -> bool {
    let bytes = handle.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

/// In-memory per-IP rate limiter for `/api/pair`: at most
/// [`PAIR_MAX_FAILURES`] failed attempts per [`PAIR_WINDOW`], then 429 until
/// the window passes. Only failures count; a successful pairing clears the
/// IP's record.
#[derive(Default)]
pub struct PairRateLimiter {
    state: Mutex<HashMap<IpAddr, Vec<Instant>>>,
}

impl PairRateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether `ip` may attempt a pairing right now. Also evicts addresses
    /// whose failures have all left the window: a wide bind would otherwise
    /// grow the map with attacker addresses that never come back.
    pub fn allows(&self, ip: IpAddr) -> bool {
        let now = Instant::now();
        let mut state = self.lock_state();
        state.retain(|_, entries| entries.iter().any(|t| now.duration_since(*t) < PAIR_WINDOW));
        let failures = {
            let entries = state.entry(ip).or_default();
            entries.retain(|t| now.duration_since(*t) < PAIR_WINDOW);
            entries.len()
        };
        if failures == 0 {
            state.remove(&ip);
        }
        failures < PAIR_MAX_FAILURES
    }

    pub fn record_failure(&self, ip: IpAddr) {
        let now = Instant::now();
        let mut state = self.lock_state();
        let entries = state.entry(ip).or_default();
        entries.push(now);
        entries.retain(|t| now.duration_since(*t) < PAIR_WINDOW);
    }

    pub fn record_success(&self, ip: IpAddr) {
        self.lock_state().remove(&ip);
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, HashMap<IpAddr, Vec<Instant>>> {
        // A poisoned map still holds usable timestamps; recover instead of
        // failing every pairing after one unrelated panic.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn codes_use_the_alphabet_and_length() {
        for _ in 0..50 {
            let code = generate_code().expect("code");
            assert_eq!(code.len(), CODE_LEN);
            assert!(code.chars().all(|c| CODE_ALPHABET.contains(&(c as u8))));
            // The ambiguous characters never appear.
            assert!(!code.contains(['0', 'O', '1', 'I']));
        }
    }

    #[test]
    fn tokens_are_base64url_32_bytes() {
        let token = new_device_token().expect("token");
        let decoded = URL_SAFE_NO_PAD.decode(&token).expect("base64url");
        assert_eq!(decoded.len(), 32);
        assert_ne!(token, new_device_token().expect("token2"));
    }

    #[test]
    fn handle_validation_matches_the_spec() {
        assert!(valid_handle("alex"));
        assert!(valid_handle("a"));
        assert!(valid_handle("0"));
        assert!(valid_handle("nick_name-x9"));
        assert!(!valid_handle(""));
        assert!(!valid_handle("Alex")); // uppercase rejected
        assert!(!valid_handle("_lex")); // must start alnum
        assert!(!valid_handle("-lex"));
        assert!(!valid_handle("al ex"));
        assert!(!valid_handle("al.ex"));
        assert!(!valid_handle(&"a".repeat(33)));
        assert!(valid_handle(&"a".repeat(32)));
    }

    #[test]
    fn rate_limit_trips_after_ten_failures_and_clears_on_success() {
        let ip = "203.0.113.7".parse().expect("ip");
        let other = "203.0.113.8".parse().expect("ip2");
        let limiter = PairRateLimiter::new();
        assert!(limiter.allows(ip));
        for _ in 0..PAIR_MAX_FAILURES {
            limiter.record_failure(ip);
        }
        assert!(!limiter.allows(ip));
        // Other IPs are unaffected.
        assert!(limiter.allows(other));
        // A success clears this IP's record.
        limiter.record_success(ip);
        assert!(limiter.allows(ip));
    }
}
