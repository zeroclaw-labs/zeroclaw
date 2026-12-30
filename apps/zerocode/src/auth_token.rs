//! Canonical shared bearer source for remote WSS connections.
//!
//! A WSS route and every connection it opens (initial connect, proactive
//! refresh, post-sleep reconnect, direct re-probe, and mid-session `-32010`
//! recovery) share one [`AuthTokenSource`] rather than snapshotting the bearer
//! at startup.
//!
//! Zerocode never holds or persists OIDC refresh tokens: daemon-held refresh
//! grants are exercised solely via the mTLS `auth/refresh` RPC.

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;
use zeroize::Zeroizing;

/// Upper bound on how far ahead of `exp` a proactive refresh fires for
/// long-lived access tokens.
const MAX_REFRESH_LEAD_SECS: u64 = 60;

/// Lower bound on proactive refresh lead for tokens longer than
/// [`SHORT_LIFETIME_SECS`].
const MIN_REFRESH_LEAD_SECS: u64 = 5;

/// Tokens at or below this lifetime refresh at half their lifetime (at least 1s
/// before expiry) so short-lived tokens still refresh proactively without
/// firing immediately on issuance.
const SHORT_LIFETIME_SECS: u64 = 10;

/// Maximum interval between awake sleep-detector checks while a WSS connection
/// is open. Bounding the sleep slice ensures wall-clock advancement across
/// system suspend is noticed promptly even when the token has a long or unknown
/// lifetime.
pub(crate) const SLEEP_CHECK_INTERVAL: Duration = Duration::from_secs(15);

/// Wall-clock minus monotonic elapsed gap treated as a system sleep/suspend.
/// Large enough to ignore ordinary NTP slews and scheduler jitter, small enough
/// to catch lid-close or host suspend before stale credentials are reused.
pub(crate) const SLEEP_GAP_THRESHOLD_MS: u64 = 15_000;

/// Cooldown after a transient `auth/refresh` or re-`initialize` failure
/// (`-32603`, timeout, etc.) so concurrent callers queued behind
/// `refresh_gate` share the failed outcome instead of firing serial retries.
pub(crate) const TRANSIENT_FAILURE_COOLDOWN_MS: u64 = 5_000;

/// Minimum monotonic delay between consecutive proactive refreshes after a
/// successful refresh (prevents tight loops on `expires_in = 1`).
const MIN_POST_REFRESH_PAUSE_MS: u64 = 1_000;

/// Minimum monotonic delay after a successful refresh when the refreshed token
/// still appears immediately due without an explicit positive `expires_in`
/// (for example, client wall clock ahead of an unverified JWT `exp`).
const SKEWED_POST_REFRESH_PAUSE_MS: u64 = 5_000;

/// Wall + monotonic clock abstraction so refresh scheduling and sleep
/// detection can be tested deterministically without real sleeping.
pub(crate) trait AuthClock: Send + Sync + fmt::Debug {
    /// Current wall-clock time as milliseconds since the Unix epoch.
    fn now_wall_ms(&self) -> i64;
    /// Current monotonic clock reading in milliseconds (does not advance
    /// during OS suspend on Linux/macOS).
    fn now_mono_ms(&self) -> u64;
}

#[derive(Debug)]
struct SystemAuthClock {
    mono_origin: Instant,
}

impl SystemAuthClock {
    fn new() -> Self {
        Self {
            mono_origin: Instant::now(),
        }
    }
}

impl AuthClock for SystemAuthClock {
    fn now_wall_ms(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    fn now_mono_ms(&self) -> u64 {
        u64::try_from(self.mono_origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

#[derive(Debug, Clone, Copy)]
struct SleepAnchor {
    wall_ms: i64,
    mono_ms: u64,
}

impl SleepAnchor {
    fn capture(clock: &dyn AuthClock) -> Self {
        Self {
            wall_ms: clock.now_wall_ms(),
            mono_ms: clock.now_mono_ms(),
        }
    }

    /// True when the wall clock jumped ahead of the monotonic clock by at
    /// least [`SLEEP_GAP_THRESHOLD_MS`]. Backward wall-clock adjustments (NTP
    /// step) are not treated as sleep.
    fn sleep_gap_detected(&self, now_wall_ms: i64, now_mono_ms: u64) -> bool {
        let wall_delta = now_wall_ms.saturating_sub(self.wall_ms);
        if wall_delta <= 0 {
            return false;
        }
        let mono_delta = now_mono_ms.saturating_sub(self.mono_ms);
        (wall_delta as u64).saturating_sub(mono_delta) >= SLEEP_GAP_THRESHOLD_MS
    }
}

/// Snapshot of the current bearer credential and its generation.
pub(crate) struct AuthSnapshot {
    pub(crate) token: Option<Zeroizing<String>>,
    pub(crate) provider: Option<String>,
    pub(crate) generation: u64,
}

impl fmt::Debug for AuthSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthSnapshot")
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
            .field("provider", &self.provider)
            .field("generation", &self.generation)
            .finish()
    }
}

/// Result of inspecting whether an open WSS connection should proactively
/// refresh now or wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProactiveAction {
    /// Refresh is not eligible or was definitively refused for this credential
    /// generation.
    Disabled,
    /// Either the token reached its proactive refresh window or a system sleep
    /// gap was detected.
    RefreshNow,
    /// No refresh is due yet; sleep for at most this duration before checking
    /// again.
    Wait(Duration),
}

struct AuthTokenState {
    token: Option<Zeroizing<String>>,
    provider: Option<String>,
    generation: u64,
    expires_at_unix: Option<i64>,
    lifetime_secs: Option<u64>,
    /// True when the bearer came from an operator-injected override
    /// (`ZEROCLAW_AUTH_TOKEN` or `auth_token_file`) and must not be silently
    /// replaced by daemon-held OIDC refresh.
    external_override: bool,
    /// True when this source is intentionally non-refreshable (e.g. one-shot
    /// `zerocode login` validation before persisting credentials).
    refresh_disabled: bool,
    /// Set once the daemon definitively refuses `auth/refresh` (`-32010` or
    /// `-32601`) for the current login generation. Cleared on
    /// [`AuthTokenSource::replace_credentials`].
    refresh_refused: bool,
    /// Monotonic deadline until which transient refresh failures are shared
    /// instead of retried by queued callers.
    transient_backoff_until_mono_ms: Option<u64>,
    /// Monotonic floor enforcing a minimum pause before the next proactive
    /// refresh after a successful refresh (guards against `expires_in = 1` or
    /// client wall-clock skew ahead of JWT `exp`).
    next_proactive_not_before_mono_ms: Option<u64>,
    sleep_anchor: SleepAnchor,
}

impl AuthTokenState {
    fn oidc_provider(&self) -> Option<&str> {
        self.provider.as_deref().filter(|provider| {
            provider
                .strip_prefix("oidc.")
                .is_some_and(|a| !a.is_empty())
        })
    }

    fn can_refresh(&self, has_mtls: bool) -> bool {
        has_mtls
            && !self.refresh_disabled
            && !self.external_override
            && self.oidc_provider().is_some()
    }

    fn refresh_at_unix(&self, now_unix: i64) -> Option<i64> {
        let exp = self.expires_at_unix?;
        let lead = proactive_lead_secs(self.lifetime_secs, exp, now_unix);
        Some(exp.saturating_sub(i64::try_from(lead).unwrap_or(i64::MAX)))
    }

    fn needs_proactive_refresh(&self, now_unix: i64) -> bool {
        self.refresh_at_unix(now_unix)
            .is_some_and(|refresh_at| now_unix >= refresh_at)
    }

    fn is_expired(&self, now_unix: i64) -> bool {
        self.expires_at_unix.is_some_and(|exp| now_unix >= exp)
    }
}

/// Shared, refreshable bearer token source for a WSS route and its sessions.
pub(crate) struct AuthTokenSource {
    state: Mutex<AuthTokenState>,
    refresh_gate: tokio::sync::Mutex<()>,
    changed: Notify,
    clock: Arc<dyn AuthClock>,
}

impl fmt::Debug for AuthTokenSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("AuthTokenSource")
            .field("token", &guard.token.as_ref().map(|_| "[REDACTED]"))
            .field("provider", &guard.provider)
            .field("generation", &guard.generation)
            .field("expires_at_unix", &guard.expires_at_unix)
            .field("lifetime_secs", &guard.lifetime_secs)
            .field("external_override", &guard.external_override)
            .field("refresh_disabled", &guard.refresh_disabled)
            .field("refresh_refused", &guard.refresh_refused)
            .finish()
    }
}

impl AuthTokenSource {
    /// Construct a shared bearer source backed by the system clocks.
    pub(crate) fn new(
        token: Option<String>,
        provider: Option<String>,
        expires_at_unix: Option<i64>,
        lifetime_secs: Option<u64>,
        external_override: bool,
    ) -> Self {
        Self::new_with_clock(
            token,
            provider,
            expires_at_unix,
            lifetime_secs,
            external_override,
            false,
            Arc::new(SystemAuthClock::new()),
        )
    }

    /// Construct a non-refreshable bearer source (used during one-shot
    /// `zerocode login` validation so a rejected login cannot silently fall
    /// back to an older device grant).
    pub(crate) fn static_only(token: Option<String>, provider: Option<String>) -> Self {
        Self::new_with_clock(
            token,
            provider,
            None,
            None,
            false,
            true,
            Arc::new(SystemAuthClock::new()),
        )
    }

    #[cfg(test)]
    pub(crate) fn with_clock(
        token: Option<String>,
        provider: Option<String>,
        expires_at_unix: Option<i64>,
        lifetime_secs: Option<u64>,
        external_override: bool,
        clock: Arc<dyn AuthClock>,
    ) -> Self {
        Self::new_with_clock(
            token,
            provider,
            expires_at_unix,
            lifetime_secs,
            external_override,
            false,
            clock,
        )
    }

    fn new_with_clock(
        token: Option<String>,
        provider: Option<String>,
        expires_at_unix: Option<i64>,
        lifetime_secs: Option<u64>,
        external_override: bool,
        refresh_disabled: bool,
        clock: Arc<dyn AuthClock>,
    ) -> Self {
        let now_unix = clock.now_wall_ms() / 1_000;
        let (computed_exp, computed_lifetime) = token
            .as_deref()
            .map(|t| combine_expiry(t, expires_at_unix, lifetime_secs, now_unix))
            .unwrap_or((expires_at_unix, lifetime_secs));
        let sleep_anchor = SleepAnchor::capture(clock.as_ref());
        Self {
            state: Mutex::new(AuthTokenState {
                token: token.map(Zeroizing::new),
                provider,
                generation: 1,
                expires_at_unix: computed_exp,
                lifetime_secs: computed_lifetime,
                external_override,
                refresh_disabled,
                refresh_refused: false,
                transient_backoff_until_mono_ms: None,
                next_proactive_not_before_mono_ms: None,
                sleep_anchor,
            }),
            refresh_gate: tokio::sync::Mutex::new(()),
            changed: Notify::new(),
            clock,
        }
    }

    /// Serialize `auth/refresh` + re-`initialize` calls sharing this source.
    pub(crate) async fn lock_refresh_gate(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.refresh_gate.lock().await
    }

    /// Wakes waiters whenever credentials or refresh state change.
    pub(crate) fn changed(&self) -> &Notify {
        &self.changed
    }

    /// Current bearer snapshot and generation.
    pub(crate) fn snapshot(&self) -> AuthSnapshot {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        AuthSnapshot {
            token: state.token.clone(),
            provider: state.provider.clone(),
            generation: state.generation,
        }
    }

    /// Current credential generation.
    pub(crate) fn generation(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    /// Configured `oidc.<alias>` provider name, if any.
    pub(crate) fn oidc_provider(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .oidc_provider()
            .map(str::to_owned)
    }

    /// Whether daemon-held OIDC refresh over mTLS is eligible for this source.
    pub(crate) fn can_refresh(&self, has_mtls: bool) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .can_refresh(has_mtls)
    }

    /// Whether the daemon has definitively refused refresh for the current
    /// credential generation.
    pub(crate) fn is_refresh_refused(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .refresh_refused
    }

    /// Record a terminal daemon refusal (`-32010` or `-32601`) for the current
    /// credential generation so neither proactive refresh nor repeated mid-
    /// session errors hammer `auth/refresh`. A refreshed token rejected by the
    /// retried RPC is also terminal for this generation.
    pub(crate) fn mark_refresh_refused(&self) {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.refresh_refused = true;
            state.sleep_anchor = SleepAnchor::capture(self.clock.as_ref());
        }
        self.changed.notify_waiters();
    }

    /// Record a transient refresh or re-`initialize` failure (`-32603`,
    /// timeout, etc.) so concurrent callers already queued behind
    /// `refresh_gate` share this failed result instead of issuing serial
    /// retries, while still allowing a later attempt after the short cooldown.
    ///
    /// Intentionally does not wake `self.changed`: a failure backoff must not
    /// prematurely end the proactive loop's retry sleep.
    pub(crate) fn record_transient_refresh_failure(&self) {
        let now_mono_ms = self.clock.now_mono_ms();
        let until = now_mono_ms.saturating_add(TRANSIENT_FAILURE_COOLDOWN_MS);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.transient_backoff_until_mono_ms = Some(until);
    }

    /// True while a recent transient refresh failure is still within its
    /// shared cooldown window.
    pub(crate) fn in_transient_backoff(&self) -> bool {
        self.transient_backoff_remaining().is_some()
    }

    /// Remaining monotonic cooldown after a recent transient refresh failure,
    /// or `None` when retries are allowed immediately.
    pub(crate) fn transient_backoff_remaining(&self) -> Option<Duration> {
        let now_mono_ms = self.clock.now_mono_ms();
        let until = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .transient_backoff_until_mono_ms?;
        (now_mono_ms < until).then(|| Duration::from_millis(until.saturating_sub(now_mono_ms)))
    }

    /// True when no bearer is held or the known access-token expiry has passed.
    pub(crate) fn token_missing_or_expired(&self) -> bool {
        let now_unix = self.clock.now_wall_ms() / 1_000;
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.token.is_none() || state.is_expired(now_unix)
    }

    /// True when a new WSS connection should run `auth/refresh` **before**
    /// sending `initialize`: missing token, expired or within proactive lead
    /// window, or a host sleep/suspend gap occurred since the last check-in.
    pub(crate) fn should_refresh_before_initialize(&self, has_mtls: bool) -> bool {
        let now_wall_ms = self.clock.now_wall_ms();
        let now_mono_ms = self.clock.now_mono_ms();
        let now_unix = now_wall_ms / 1_000;
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.can_refresh(has_mtls) || state.refresh_refused {
            return false;
        }
        state.token.is_none()
            || state.needs_proactive_refresh(now_unix)
            || state
                .sleep_anchor
                .sleep_gap_detected(now_wall_ms, now_mono_ms)
    }

    /// Inspect whether an open connection should proactively refresh right now
    /// or wait. When no refresh is due, slides the sleep anchor forward so
    /// long awake uptimes never accumulate minor clock slew into a false sleep.
    pub(crate) fn proactive_check(&self, has_mtls: bool) -> ProactiveAction {
        let now_wall_ms = self.clock.now_wall_ms();
        let now_mono_ms = self.clock.now_mono_ms();
        let now_unix = now_wall_ms / 1_000;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.can_refresh(has_mtls) || state.refresh_refused {
            return ProactiveAction::Disabled;
        }
        // Honor a recent transient-failure cooldown before checking the sleep
        // gap so repeated `-32603` replies after suspend cannot spin. Preserve
        // `sleep_anchor` untouched so the sleep refresh still runs once the
        // cooldown expires.
        if let Some(until) = state.transient_backoff_until_mono_ms
            && now_mono_ms < until
        {
            let wait = Duration::from_millis(until.saturating_sub(now_mono_ms).max(1))
                .min(SLEEP_CHECK_INTERVAL);
            return ProactiveAction::Wait(wait);
        }
        if state
            .sleep_anchor
            .sleep_gap_detected(now_wall_ms, now_mono_ms)
        {
            return ProactiveAction::RefreshNow;
        }
        if let Some(floor) = state.next_proactive_not_before_mono_ms
            && now_mono_ms < floor
        {
            state.sleep_anchor = SleepAnchor {
                wall_ms: now_wall_ms,
                mono_ms: now_mono_ms,
            };
            let wait = Duration::from_millis(floor.saturating_sub(now_mono_ms).max(1))
                .min(SLEEP_CHECK_INTERVAL);
            return ProactiveAction::Wait(wait);
        }
        if state.token.is_none() || state.needs_proactive_refresh(now_unix) {
            return ProactiveAction::RefreshNow;
        }
        // Awake and not due yet: advance the sliding sleep anchor.
        state.sleep_anchor = SleepAnchor {
            wall_ms: now_wall_ms,
            mono_ms: now_mono_ms,
        };
        let sleep_dur = match state.refresh_at_unix(now_unix) {
            Some(refresh_at) => {
                let remaining_ms = refresh_at
                    .saturating_mul(1_000)
                    .saturating_sub(now_wall_ms)
                    .max(1);
                let remaining = Duration::from_millis(u64::try_from(remaining_ms).unwrap_or(1));
                remaining.min(SLEEP_CHECK_INTERVAL)
            }
            None => SLEEP_CHECK_INTERVAL,
        };
        ProactiveAction::Wait(sleep_dur)
    }

    /// Store a freshly minted access token returned by `auth/refresh`.
    pub(crate) fn record_refreshed_token(&self, access_token: String, expires_in: Option<u64>) {
        let now_wall_ms = self.clock.now_wall_ms();
        let now_mono_ms = self.clock.now_mono_ms();
        let now_unix = now_wall_ms / 1_000;
        // When the daemon reports an authoritative relative `expires_in`,
        // anchor expiry to `now_unix + expires_in` rather than letting a fast
        // client wall clock vs an unverified JWT `exp` drag a brand-new token
        // into the past. Fall back to JWT `exp` only when `expires_in` is absent.
        let (computed_exp, computed_lifetime) = match expires_in {
            Some(secs) => (
                Some(now_unix.saturating_add(i64::try_from(secs).unwrap_or(i64::MAX))),
                Some(secs),
            ),
            None => combine_expiry(&access_token, None, None, now_unix),
        };
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.token = Some(Zeroizing::new(access_token));
            state.generation = state.generation.saturating_add(1);
            state.expires_at_unix = computed_exp;
            state.lifetime_secs = computed_lifetime;
            state.refresh_refused = false;
            state.transient_backoff_until_mono_ms = None;
            let pause_ms = if state.needs_proactive_refresh(now_unix) {
                // Token did not move the next refresh into the future (e.g.
                // `expires_in = 1`, or client wall clock ahead of JWT `exp`).
                match expires_in {
                    Some(secs) if secs >= 1 => secs
                        .saturating_mul(1_000)
                        .clamp(MIN_POST_REFRESH_PAUSE_MS, SKEWED_POST_REFRESH_PAUSE_MS),
                    _ => SKEWED_POST_REFRESH_PAUSE_MS,
                }
            } else {
                MIN_POST_REFRESH_PAUSE_MS
            };
            state.next_proactive_not_before_mono_ms = Some(now_mono_ms.saturating_add(pause_ms));
            state.sleep_anchor = SleepAnchor {
                wall_ms: now_wall_ms,
                mono_ms: now_mono_ms,
            };
        }
        self.changed.notify_waiters();
    }

    /// Replace the credential after an interactive renewal (`login::renew_expired`).
    /// Clears any prior refresh refusal because the new login may bind a fresh
    /// daemon-held refresh grant.
    pub(crate) fn replace_credentials(
        &self,
        token: Option<String>,
        provider: Option<String>,
        expires_at_unix: Option<i64>,
        lifetime_secs: Option<u64>,
        external_override: bool,
    ) {
        let now_wall_ms = self.clock.now_wall_ms();
        let now_mono_ms = self.clock.now_mono_ms();
        let now_unix = now_wall_ms / 1_000;
        let (computed_exp, computed_lifetime) = token
            .as_deref()
            .map(|t| combine_expiry(t, expires_at_unix, lifetime_secs, now_unix))
            .unwrap_or((expires_at_unix, lifetime_secs));
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.token = token.map(Zeroizing::new);
            state.provider = provider;
            state.generation = state.generation.saturating_add(1);
            state.expires_at_unix = computed_exp;
            state.lifetime_secs = computed_lifetime;
            state.external_override = external_override;
            state.refresh_refused = false;
            state.transient_backoff_until_mono_ms = None;
            state.next_proactive_not_before_mono_ms = None;
            state.sleep_anchor = SleepAnchor {
                wall_ms: now_wall_ms,
                mono_ms: now_mono_ms,
            };
        }
        self.changed.notify_waiters();
    }
}

/// Extract `(exp, iat)` claims from an unverified JWT payload strictly as a
/// proactive refresh-scheduling hint. Never used for authentication or
/// authorization — the daemon verifies every bearer.
pub(crate) fn jwt_expiry_hint(token: &str) -> Option<(i64, Option<i64>)> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    use base64::Engine as _;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    let exp = claims.get("exp").and_then(serde_json::Value::as_i64)?;
    let iat = claims.get("iat").and_then(serde_json::Value::as_i64);
    Some((exp, iat))
}

fn combine_expiry(
    token: &str,
    explicit_expires_at: Option<i64>,
    explicit_lifetime: Option<u64>,
    now_unix: i64,
) -> (Option<i64>, Option<u64>) {
    let jwt = jwt_expiry_hint(token);
    let jwt_exp = jwt.map(|(exp, _)| exp);
    let expires_at = match (explicit_expires_at, jwt_exp) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let lifetime = explicit_lifetime
        .or_else(|| {
            jwt.and_then(|(exp, iat)| {
                let iat = iat?;
                (exp > iat).then_some(u64::try_from(exp - iat).ok()?)
            })
        })
        .or_else(|| {
            expires_at
                .and_then(|exp| (exp > now_unix).then_some(u64::try_from(exp - now_unix).ok()?))
        });
    (expires_at, lifetime)
}

/// Compute how many seconds ahead of `exp` to schedule proactive refresh.
fn proactive_lead_secs(lifetime_secs: Option<u64>, exp_unix: i64, now_unix: i64) -> u64 {
    let lifetime = lifetime_secs
        .unwrap_or_else(|| u64::try_from(exp_unix.saturating_sub(now_unix).max(0)).unwrap_or(0));
    if lifetime <= SHORT_LIFETIME_SECS {
        (lifetime / 2).max(1)
    } else {
        (lifetime / 5).clamp(MIN_REFRESH_LEAD_SECS, MAX_REFRESH_LEAD_SECS)
    }
}

#[cfg(test)]
pub(crate) mod test_clock {
    use super::AuthClock;
    use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
    use std::time::Duration;

    /// Controllable wall + monotonic clock for deterministic refresh and sleep
    /// tests.
    #[derive(Debug)]
    pub(crate) struct TestAuthClock {
        wall_ms: AtomicI64,
        mono_ms: AtomicU64,
    }

    impl TestAuthClock {
        pub(crate) fn new(initial_wall_secs: i64) -> Self {
            Self {
                wall_ms: AtomicI64::new(initial_wall_secs.saturating_mul(1_000)),
                mono_ms: AtomicU64::new(0),
            }
        }

        /// Advance both wall and monotonic clocks together (normal awake time).
        pub(crate) fn advance_awake(&self, delta: Duration) {
            let ms = u64::try_from(delta.as_millis()).unwrap_or(u64::MAX);
            self.wall_ms
                .fetch_add(i64::try_from(ms).unwrap_or(i64::MAX), Ordering::AcqRel);
            self.mono_ms.fetch_add(ms, Ordering::AcqRel);
        }

        /// Advance wall clock without advancing monotonic clock (simulates OS
        /// suspend / laptop lid closed).
        pub(crate) fn simulate_sleep(&self, suspend_duration: Duration) {
            let ms = i64::try_from(suspend_duration.as_millis()).unwrap_or(i64::MAX);
            self.wall_ms.fetch_add(ms, Ordering::AcqRel);
        }

        /// Step the wall clock backwards (simulates an NTP correction).
        pub(crate) fn step_wall_backwards(&self, delta: Duration) {
            let ms = i64::try_from(delta.as_millis()).unwrap_or(i64::MAX);
            self.wall_ms.fetch_sub(ms, Ordering::AcqRel);
        }
    }

    impl AuthClock for TestAuthClock {
        fn now_wall_ms(&self) -> i64 {
            self.wall_ms.load(Ordering::Acquire)
        }

        fn now_mono_ms(&self) -> u64 {
            self.mono_ms.load(Ordering::Acquire)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_clock::TestAuthClock;
    use super::*;

    fn synthetic_jwt(iat: Option<i64>, exp: i64) -> String {
        use base64::Engine as _;
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"alg":"RS256","typ":"at+jwt"}"#);
        let mut payload = serde_json::json!({ "sub": "alice", "exp": exp });
        if let Some(iat) = iat {
            payload["iat"] = serde_json::json!(iat);
        }
        let body =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes());
        format!("{header}.{body}.synthetic-sig")
    }

    #[test]
    fn debug_redacts_bearer_token() {
        let source = AuthTokenSource::new(
            Some("secret-bearer-token-value".to_string()),
            Some("oidc.corp".to_string()),
            None,
            None,
            false,
        );
        let rendered = format!("{source:?}");
        assert!(!rendered.contains("secret-bearer-token-value"));
        assert!(rendered.contains("[REDACTED]"));

        let snap = source.snapshot();
        let snap_rendered = format!("{snap:?}");
        assert!(!snap_rendered.contains("secret-bearer-token-value"));
        assert!(snap_rendered.contains("[REDACTED]"));
    }

    #[test]
    fn eligibility_requires_oidc_provider_mtls_and_no_external_override() {
        let clock = Arc::new(TestAuthClock::new(1_000));
        let ok = AuthTokenSource::with_clock(
            Some("tok".into()),
            Some("oidc.corp".into()),
            None,
            None,
            false,
            Arc::clone(&clock) as Arc<dyn AuthClock>,
        );
        assert!(ok.can_refresh(true));
        assert!(!ok.can_refresh(false), "mTLS client cert is required");

        let external = AuthTokenSource::with_clock(
            Some("tok".into()),
            Some("oidc.corp".into()),
            None,
            None,
            true,
            Arc::clone(&clock) as Arc<dyn AuthClock>,
        );
        assert!(
            !external.can_refresh(true),
            "ZEROCLAW_AUTH_TOKEN / auth_token_file overrides must not auto-refresh"
        );

        let native = AuthTokenSource::with_clock(
            Some("tok".into()),
            Some("native".into()),
            None,
            None,
            false,
            Arc::clone(&clock) as Arc<dyn AuthClock>,
        );
        assert!(!native.can_refresh(true));

        let empty_alias = AuthTokenSource::with_clock(
            Some("tok".into()),
            Some("oidc.".into()),
            None,
            None,
            false,
            Arc::clone(&clock) as Arc<dyn AuthClock>,
        );
        assert!(!empty_alias.can_refresh(true));

        let static_only =
            AuthTokenSource::static_only(Some("tok".into()), Some("oidc.corp".into()));
        assert!(!static_only.can_refresh(true));
    }

    #[test]
    fn jwt_exp_schedules_proactive_refresh_ahead_of_expiry() {
        let clock = Arc::new(TestAuthClock::new(1_000));
        // 300s lifetime (iat=1000, exp=1300) -> lead = 60s -> refresh at 1240.
        let jwt = synthetic_jwt(Some(1_000), 1_300);
        let source = AuthTokenSource::with_clock(
            Some(jwt),
            Some("oidc.corp".into()),
            None,
            None,
            false,
            Arc::clone(&clock) as Arc<dyn AuthClock>,
        );

        assert!(!source.should_refresh_before_initialize(true));
        assert!(matches!(
            source.proactive_check(true),
            ProactiveAction::Wait(d) if d == SLEEP_CHECK_INTERVAL
        ));

        // Advance awake to t=1239 (1s before proactive window): still waiting.
        for _ in 0..239 {
            clock.advance_awake(Duration::from_secs(1));
            assert!(matches!(
                source.proactive_check(true),
                ProactiveAction::Wait(_)
            ));
        }

        // At t=1240 (60s ahead of exp=1300): proactive refresh fires.
        clock.advance_awake(Duration::from_secs(1));
        assert_eq!(source.proactive_check(true), ProactiveAction::RefreshNow);
        assert!(source.should_refresh_before_initialize(true));
        assert!(
            !source.token_missing_or_expired(),
            "proactive refresh fires before actual expiry"
        );
    }

    #[test]
    fn explicit_expires_in_caps_later_jwt_exp() {
        let clock = Arc::new(TestAuthClock::new(1_000));
        // JWT expires at +300s, but daemon reported expires_in=60 (e.g.
        // revalidate_by cap). Lead for 60s lifetime = 12s -> refresh at 1048.
        let jwt = synthetic_jwt(Some(1_000), 1_300);
        let source = AuthTokenSource::with_clock(
            Some("initial".into()),
            Some("oidc.corp".into()),
            Some(1_500),
            Some(500),
            false,
            Arc::clone(&clock) as Arc<dyn AuthClock>,
        );
        source.record_refreshed_token(jwt, Some(60));
        assert_eq!(source.generation(), 2);

        clock.advance_awake(Duration::from_secs(47));
        assert!(matches!(
            source.proactive_check(true),
            ProactiveAction::Wait(d) if d == Duration::from_secs(1)
        ));

        clock.advance_awake(Duration::from_secs(1));
        assert_eq!(source.proactive_check(true), ProactiveAction::RefreshNow);
    }

    #[test]
    fn sleep_gap_triggers_refresh_while_backward_ntp_and_awake_time_do_not() {
        let clock = Arc::new(TestAuthClock::new(1_000));
        // Long-lived opaque token with no exp: awake time never triggers
        // proactive refresh, but OS suspend does.
        let source = AuthTokenSource::with_clock(
            Some("opaque-token".into()),
            Some("oidc.corp".into()),
            None,
            None,
            false,
            Arc::clone(&clock) as Arc<dyn AuthClock>,
        );

        // Normal awake time across many intervals slides the anchor.
        for _ in 0..10 {
            clock.advance_awake(Duration::from_secs(10));
            assert_eq!(
                source.proactive_check(true),
                ProactiveAction::Wait(SLEEP_CHECK_INTERVAL)
            );
            assert!(!source.should_refresh_before_initialize(true));
        }

        // Backward wall-clock NTP step is ignored.
        clock.step_wall_backwards(Duration::from_secs(60));
        assert_eq!(
            source.proactive_check(true),
            ProactiveAction::Wait(SLEEP_CHECK_INTERVAL)
        );

        // Host suspend (wall advances 120s while monotonic stays put).
        clock.simulate_sleep(Duration::from_secs(120));
        assert!(source.should_refresh_before_initialize(true));
        assert_eq!(source.proactive_check(true), ProactiveAction::RefreshNow);

        // Recording a refreshed token resets the sleep anchor and advances generation.
        source.record_refreshed_token("fresh-after-sleep".into(), Some(300));
        assert!(!source.should_refresh_before_initialize(true));
        assert_eq!(
            source.snapshot().token.as_deref().map(String::as_str),
            Some("fresh-after-sleep")
        );
    }

    #[test]
    fn refusal_is_sticky_until_credentials_are_replaced() {
        let clock = Arc::new(TestAuthClock::new(1_000));
        let source = AuthTokenSource::with_clock(
            Some("tok-1".into()),
            Some("oidc.corp".into()),
            Some(900),
            Some(300),
            false,
            Arc::clone(&clock) as Arc<dyn AuthClock>,
        );
        assert!(source.should_refresh_before_initialize(true));
        source.mark_refresh_refused();
        assert!(source.is_refresh_refused());
        assert!(!source.should_refresh_before_initialize(true));
        assert_eq!(source.proactive_check(true), ProactiveAction::Disabled);

        // Interactive renewal replaces credentials and clears refusal.
        source.replace_credentials(
            Some("tok-2".into()),
            Some("oidc.corp".into()),
            Some(1_300),
            Some(300),
            false,
        );
        assert!(!source.is_refresh_refused());
        assert_eq!(source.generation(), 2);
        assert_eq!(
            source.snapshot().token.as_deref().map(String::as_str),
            Some("tok-2")
        );
    }

    #[test]
    fn short_lived_token_refreshes_at_half_lifetime() {
        let clock = Arc::new(TestAuthClock::new(1_000));
        let source = AuthTokenSource::with_clock(
            Some("short".into()),
            Some("oidc.corp".into()),
            Some(1_004),
            Some(4),
            false,
            Arc::clone(&clock) as Arc<dyn AuthClock>,
        );
        clock.advance_awake(Duration::from_secs(1));
        assert!(matches!(
            source.proactive_check(true),
            ProactiveAction::Wait(d) if d == Duration::from_secs(1)
        ));
        clock.advance_awake(Duration::from_secs(1));
        assert_eq!(source.proactive_check(true), ProactiveAction::RefreshNow);
    }

    #[test]
    fn post_refresh_pause_prevents_spin_on_one_second_or_clock_skewed_tokens() {
        let clock = Arc::new(TestAuthClock::new(1_000));
        let source = AuthTokenSource::with_clock(
            Some("tok-0".into()),
            Some("oidc.corp".into()),
            Some(999),
            Some(60),
            false,
            Arc::clone(&clock) as Arc<dyn AuthClock>,
        );

        // Case 1: daemon returns expires_in = 1 -> must wait 1s instead of spinning.
        source.record_refreshed_token("tok-1s".into(), Some(1));
        assert_eq!(
            source.proactive_check(true),
            ProactiveAction::Wait(Duration::from_secs(1))
        );
        clock.advance_awake(Duration::from_millis(999));
        assert!(matches!(
            source.proactive_check(true),
            ProactiveAction::Wait(_)
        ));
        clock.advance_awake(Duration::from_millis(1));
        assert_eq!(source.proactive_check(true), ProactiveAction::RefreshNow);

        // Case 2: client wall clock ahead of JWT exp when expires_in is None ->
        // must pause for the skewed post-refresh floor (5s), not spin.
        let skewed_jwt = synthetic_jwt(Some(800), 940);
        source.record_refreshed_token(skewed_jwt, None);
        assert_eq!(
            source.proactive_check(true),
            ProactiveAction::Wait(Duration::from_millis(SKEWED_POST_REFRESH_PAUSE_MS))
        );

        // Case 3: client wall clock ahead of JWT exp when daemon supplies
        // relative expires_in = 60 -> trust expires_in (lead = 12s -> wait until +48s).
        let skewed_jwt_with_rel = synthetic_jwt(Some(800), 940);
        source.record_refreshed_token(skewed_jwt_with_rel, Some(60));
        clock.advance_awake(Duration::from_secs(47));
        assert!(matches!(
            source.proactive_check(true),
            ProactiveAction::Wait(d) if d == Duration::from_secs(1)
        ));
        clock.advance_awake(Duration::from_secs(1));
        assert_eq!(source.proactive_check(true), ProactiveAction::RefreshNow);
    }

    #[test]
    fn transient_failure_cooldown_shares_failure_then_expires() {
        let clock = Arc::new(TestAuthClock::new(1_000));
        let source = AuthTokenSource::with_clock(
            Some("tok-1".into()),
            Some("oidc.corp".into()),
            Some(990),
            Some(60),
            false,
            Arc::clone(&clock) as Arc<dyn AuthClock>,
        );
        assert!(!source.in_transient_backoff());
        assert_eq!(source.transient_backoff_remaining(), None);
        source.record_transient_refresh_failure();
        assert!(source.in_transient_backoff());
        assert_eq!(
            source.transient_backoff_remaining(),
            Some(Duration::from_millis(TRANSIENT_FAILURE_COOLDOWN_MS))
        );
        assert_eq!(
            source.proactive_check(true),
            ProactiveAction::Wait(Duration::from_millis(TRANSIENT_FAILURE_COOLDOWN_MS))
        );

        clock.advance_awake(Duration::from_millis(TRANSIENT_FAILURE_COOLDOWN_MS - 1));
        assert!(source.in_transient_backoff());
        assert_eq!(
            source.transient_backoff_remaining(),
            Some(Duration::from_millis(1))
        );

        clock.advance_awake(Duration::from_millis(1));
        assert!(!source.in_transient_backoff());
        assert_eq!(source.transient_backoff_remaining(), None);
        assert_eq!(source.proactive_check(true), ProactiveAction::RefreshNow);
    }

    #[test]
    fn transient_failure_cooldown_wins_over_sleep_gap_and_preserves_it() {
        let clock = Arc::new(TestAuthClock::new(1_000));
        let source = AuthTokenSource::with_clock(
            Some("opaque-tok".into()),
            Some("oidc.corp".into()),
            None,
            None,
            false,
            Arc::clone(&clock) as Arc<dyn AuthClock>,
        );
        clock.simulate_sleep(Duration::from_secs(120));
        assert_eq!(source.proactive_check(true), ProactiveAction::RefreshNow);

        // Simulate a transient `-32603` on the post-sleep refresh.
        source.record_transient_refresh_failure();
        assert_eq!(
            source.proactive_check(true),
            ProactiveAction::Wait(Duration::from_millis(TRANSIENT_FAILURE_COOLDOWN_MS)),
            "cooldown must apply even when a sleep gap is pending"
        );

        // Once the cooldown elapses, the unconsumed sleep gap still triggers refresh.
        clock.advance_awake(Duration::from_millis(TRANSIENT_FAILURE_COOLDOWN_MS));
        assert_eq!(source.proactive_check(true), ProactiveAction::RefreshNow);
    }
}
