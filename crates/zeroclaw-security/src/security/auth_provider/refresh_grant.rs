//! Daemon-held OIDC refresh grants (ADR-017, "Keep device sessions alive
//! through IdP refresh, held by the daemon").
//!
//! An IdP returns a refresh token when the device grant or a browser sign-in
//! completes, which is before the certificate request that creates the
//! device's ledger `device_id`. This module holds that refresh token in memory
//! as a [`PendingGrant`] keyed by a hash of the access token from the same
//! token response, because that access token is what the certificate request
//! then presents as its bearer. The certificate route claims the pending grant
//! once, only for the provider and principal the bearer verified as, seals it
//! through the [`SecretStore`], and the certificate ledger stores it in the
//! same transaction that publishes the certificate (see
//! `CertLedger::record_issued_with_refresh_grant`).
//!
//! Clients never hold a refresh token, and a grant is never a bearer
//! credential: it is only ever redeemed by the daemon, for the device whose
//! certificate owns it.
//!
//! [`GrantRefresher`] is that redemption. Refreshes of one grant are
//! single-flight. A version compare-and-set means a deletion that lands while
//! the IdP call is in flight stores nothing and releases nothing. The rotated
//! refresh token is sealed and stored before the access token is released.
//! Any OAuth refusal deletes the grant. An unknown outcome is marked and
//! retried once; a second unknown outcome deletes the grant rather than
//! looping.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use parking_lot::Mutex;
use sha2::{Digest as _, Sha256};
use zeroclaw_api::principal::PrincipalId;
use zeroize::Zeroizing;

use super::enrollment::{
    ClientAuthentication, Enrollment, RefreshFailure, RefreshOutcome, RevocationOutcome,
};
use crate::security::SecretStore;
use crate::security::cert_ledger::{CertLedger, RefreshOwner};

/// The longest a pending grant is held, whatever the access token's or the
/// device code's advertised lifetime. RFC 8628 sets no ceiling on a device
/// code's `expires_in`; this matches the ceiling Zerocode applies to it.
pub const MAX_PENDING_GRANT_LIFETIME: Duration = Duration::from_secs(3600);

/// How many pending grants are held at once. A pending grant exists only
/// between a sign-in and its certificate request, so a real deployment holds
/// a handful; the bound keeps a flood of sign-ins from growing memory without
/// limit. Past it a new grant is not held, and that device simply has no
/// refresh grant until its next sign-in.
pub const MAX_PENDING_GRANTS: usize = 1024;

/// The provider and principal a refresh token was issued for. Recorded with
/// the grant and required to match on every later use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantBinding {
    /// The `[oidc.<alias>]` entry the sign-in went through.
    pub alias: String,
    /// That entry's issuer at sign-in.
    pub issuer: String,
    /// That entry's effective client id at sign-in.
    pub client_id: String,
    /// The canonical principal the sign-in verified as (issuer and `sub`).
    pub principal: PrincipalId,
}

/// A refresh token waiting for the certificate request of the sign-in that
/// produced it.
pub struct PendingGrant {
    binding: GrantBinding,
    client_auth: ClientAuthentication,
    refresh_token: Zeroizing<String>,
    provider_incarnation: String,
}

impl PendingGrant {
    /// `client_auth` is the method the token response was obtained with, so a
    /// refresh can authenticate the same way.
    pub fn new(
        binding: GrantBinding,
        client_auth: ClientAuthentication,
        refresh_token: String,
        provider_incarnation: impl Into<String>,
    ) -> Self {
        Self {
            binding,
            client_auth,
            refresh_token: Zeroizing::new(refresh_token),
            provider_incarnation: provider_incarnation.into(),
        }
    }

    pub fn provider_incarnation(&self) -> &str {
        &self.provider_incarnation
    }

    pub fn with_provider_incarnation(mut self, provider_incarnation: impl Into<String>) -> Self {
        self.provider_incarnation = provider_incarnation.into();
        self
    }

    pub fn binding(&self) -> &GrantBinding {
        &self.binding
    }

    /// Seal the refresh token for storage. Fails rather than produce a grant
    /// when the store did not encrypt it: with secrets encryption turned off
    /// the store returns plaintext, and a refresh token is never stored in
    /// plaintext. The device then has no refresh grant.
    pub fn seal(self, store: &SecretStore) -> Result<SealedRefreshGrant> {
        let sealed = store.encrypt(&self.refresh_token)?;
        if !SecretStore::is_secure_encrypted(&sealed) {
            bail!(
                "secrets encryption is disabled, so the refresh token was not retained; \
                 enable [secrets] encrypt to keep device sessions alive through refresh"
            );
        }
        Ok(SealedRefreshGrant {
            binding: self.binding,
            client_auth: self.client_auth,
            sealed_refresh_token: sealed,
            provider_incarnation: self.provider_incarnation,
        })
    }
}

impl std::fmt::Debug for PendingGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingGrant")
            .field("binding", &self.binding)
            .field("client_auth", &self.client_auth)
            .field("refresh_token", &"<redacted>")
            .finish()
    }
}

/// A refresh grant as the certificate ledger stores it: the binding, the
/// client authentication, and the refresh token sealed through the
/// [`SecretStore`].
#[derive(Clone)]
pub struct SealedRefreshGrant {
    binding: GrantBinding,
    client_auth: ClientAuthentication,
    sealed_refresh_token: String,
    provider_incarnation: String,
}

impl SealedRefreshGrant {
    /// Rebuild a grant from its stored columns.
    pub(crate) fn from_stored(
        binding: GrantBinding,
        client_auth: ClientAuthentication,
        sealed_refresh_token: String,
        provider_incarnation: String,
    ) -> Self {
        Self {
            binding,
            client_auth,
            sealed_refresh_token,
            provider_incarnation,
        }
    }

    pub fn provider_incarnation(&self) -> &str {
        &self.provider_incarnation
    }

    pub fn with_provider_incarnation(mut self, provider_incarnation: impl Into<String>) -> Self {
        self.provider_incarnation = provider_incarnation.into();
        self
    }

    pub fn binding(&self) -> &GrantBinding {
        &self.binding
    }

    pub fn client_auth(&self) -> ClientAuthentication {
        self.client_auth
    }

    pub(crate) fn sealed_refresh_token(&self) -> &str {
        &self.sealed_refresh_token
    }

    /// The refresh token, for redeeming it. Refuses a stored value that is not
    /// sealed, so plaintext that reached the table some other way is never
    /// sent to an IdP.
    pub fn unseal(&self, store: &SecretStore) -> Result<Zeroizing<String>> {
        if !SecretStore::is_secure_encrypted(&self.sealed_refresh_token) {
            bail!("stored refresh grant is not sealed; refusing to use it");
        }
        Ok(Zeroizing::new(store.decrypt(&self.sealed_refresh_token)?))
    }
}

/// A stored grant plus the identity a refresh compares against.
///
/// `grant_id` is assigned when the grant is stored and is not reused by a
/// replacement. `version` changes when an attempt begins and when it commits.
/// Deleting the row invalidates both, so a refresh still waiting on the IdP
/// cannot store or release onto a grant that sign-out, revocation, or a new
/// sign-in has replaced.
#[derive(Clone)]
pub(crate) struct StoredRefreshGrant {
    sealed: SealedRefreshGrant,
    grant_id: String,
    version: i64,
    in_flight: bool,
    uncertain: bool,
}

impl StoredRefreshGrant {
    pub(crate) fn from_row(
        sealed: SealedRefreshGrant,
        grant_id: String,
        version: i64,
        in_flight: bool,
        uncertain: bool,
    ) -> Self {
        Self {
            sealed,
            grant_id,
            version,
            in_flight,
            uncertain,
        }
    }

    pub(crate) fn sealed(&self) -> &SealedRefreshGrant {
        &self.sealed
    }

    pub(crate) fn into_sealed(self) -> SealedRefreshGrant {
        self.sealed
    }

    pub(crate) fn grant_id(&self) -> &str {
        &self.grant_id
    }

    pub(crate) fn version(&self) -> i64 {
        self.version
    }

    pub(crate) fn in_flight(&self) -> bool {
        self.in_flight
    }

    pub(crate) fn uncertain(&self) -> bool {
        self.uncertain
    }
}

impl std::fmt::Debug for StoredRefreshGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredRefreshGrant")
            .field("sealed", &self.sealed)
            .field("grant_id", &self.grant_id)
            .field("version", &self.version)
            .field("in_flight", &self.in_flight)
            .field("uncertain", &self.uncertain)
            .finish()
    }
}

/// How [`CertLedger::begin_refresh_attempt`] claims the grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefreshBegin {
    /// No attempt is in flight and the previous outcome is known.
    Fresh,
    /// The previous outcome was unknown. This is the one retry.
    Retry,
    /// A previous attempt left an in-flight marker without settling. The
    /// exclusive owner and per-grant flight prove it is not still running.
    Takeover,
}

impl std::fmt::Debug for SealedRefreshGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SealedRefreshGrant")
            .field("binding", &self.binding)
            .field("client_auth", &self.client_auth)
            .field("sealed_refresh_token", &"<redacted>")
            .finish()
    }
}

/// How long to hold a pending grant: no longer than its paired access token,
/// capped at the sign-in flow's lifetime (the device code's) and at
/// [`MAX_PENDING_GRANT_LIFETIME`]. An access token with no advertised
/// lifetime is held for the flow's lifetime.
pub fn pending_lifetime(access_token_expires_in: Option<u64>, flow_lifetime: Duration) -> Duration {
    let ceiling = flow_lifetime.min(MAX_PENDING_GRANT_LIFETIME);
    access_token_expires_in.map_or(ceiling, |secs| Duration::from_secs(secs).min(ceiling))
}

struct HeldGrant {
    grant: PendingGrant,
    expires_at: Instant,
}

/// The pending grants of in-flight sign-ins, in memory only. Nothing here
/// survives a restart: a sign-in interrupted by one leaves its device with no
/// refresh grant until the next sign-in.
#[derive(Default)]
pub struct PendingGrants {
    held: Mutex<HashMap<[u8; 32], HeldGrant>>,
}

impl PendingGrants {
    /// Hold `grant` for `lifetime` (see [`pending_lifetime`]) until the
    /// certificate request that presents `access_token` claims it.
    ///
    /// Returns `false`, holding nothing, when the lifetime is zero, the bound
    /// is reached, or the access token is already holding a grant. A repeated
    /// access token is ambiguous, so both grants are dropped rather than one
    /// being chosen.
    pub fn hold(&self, access_token: &str, grant: PendingGrant, lifetime: Duration) -> bool {
        Instant::now()
            .checked_add(lifetime)
            .is_some_and(|expires_at| self.hold_until(access_token, grant, expires_at))
    }

    /// Stage a grant with an absolute deadline established before token
    /// verification. Neither verification nor waiting for the lock gives it
    /// more time to be claimed.
    pub fn hold_until(&self, access_token: &str, grant: PendingGrant, expires_at: Instant) -> bool {
        let key = token_key(access_token);
        let mut held = self.held.lock();
        let now = Instant::now();
        if expires_at <= now {
            return false;
        }
        held.retain(|_, entry| entry.expires_at > now);
        if held.remove(&key).is_some() {
            return false;
        }
        if held.len() >= MAX_PENDING_GRANTS {
            return false;
        }
        held.insert(key, HeldGrant { grant, expires_at });
        true
    }

    /// Claim the grant held for `access_token`, for a certificate request
    /// whose bearer verified as `presented`.
    ///
    /// The grant is removed whether or not it is returned: a claim through
    /// another provider or as another principal fails closed, and the grant
    /// does not wait for a second attempt. An expired grant is never returned.
    pub fn claim(&self, access_token: &str, presented: &GrantBinding) -> Option<PendingGrant> {
        let entry = self.held.lock().remove(&token_key(access_token))?;
        if entry.expires_at <= Instant::now() || entry.grant.binding != *presented {
            return None;
        }
        Some(entry.grant)
    }

    /// Drop every entry whose lifetime has run out, freeing the refresh token
    /// it held.
    ///
    /// [`len`](Self::len) already hides expired entries, but hiding is not
    /// dropping: an abandoned sign-in would otherwise keep its zeroizing token
    /// in memory until the next [`hold`](Self::hold) prunes it. This takes the
    /// lock once and samples the clock once, so a sweep never races a grant
    /// that is still live when it starts.
    pub fn sweep_expired(&self) {
        let mut held = self.held.lock();
        let now = Instant::now();
        held.retain(|_, entry| entry.expires_at > now);
    }

    /// How many unexpired grants are held.
    pub fn len(&self) -> usize {
        self.held
            .lock()
            .values()
            .filter(|entry| entry.expires_at > Instant::now())
            .count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl std::fmt::Debug for PendingGrants {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingGrants")
            .field("held", &self.held.lock().len())
            .finish()
    }
}

/// The key a pending grant is held under: a SHA-256 of its paired access
/// token, so the map never holds a bearer credential.
fn token_key(access_token: &str) -> [u8; 32] {
    Sha256::digest(access_token.as_bytes()).into()
}

/// Redeems a stored refresh grant at the IdP. Share one refresher across all
/// requests for its ledger; ownership lasts until the refresher is dropped.
pub struct GrantRefresher {
    ledger: Arc<CertLedger>,
    secrets: Arc<SecretStore>,
    flights: Mutex<HashMap<FlightKey, FlightSlot>>,
    _owner: RefreshOwner,
}

/// The exact ledger grant a released access token was checked against.
#[derive(Clone, PartialEq, Eq)]
struct RefreshStamp {
    binding: GrantBinding,
    device_id: String,
    grant_id: String,
    version: i64,
}

/// An access token released only after its refresh token was stored and the
/// grant was still the one the attempt started from.
#[derive(Clone, PartialEq, Eq)]
pub struct RefreshedAccess {
    access_token: Zeroizing<String>,
    expires_in: Option<u64>,
    verification: RefreshVerification,
    stamp: Arc<RefreshStamp>,
}

impl RefreshedAccess {
    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    pub fn expires_in(&self) -> Option<u64> {
        self.expires_in
    }

    /// Policy-neutral evidence returned by the access-token verifier.
    pub fn verification(&self) -> &RefreshVerification {
        &self.verification
    }

    /// The provider and principal binding verified for this refreshed token.
    pub fn binding(&self) -> &GrantBinding {
        &self.stamp.binding
    }
}

impl std::fmt::Debug for RefreshedAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RefreshedAccess")
            .field("access_token", &"<redacted>")
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

/// What a refresh attempt did. Token material appears only in
/// [`RefreshAttempt::Released`], and that variant's `Debug` redacts it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefreshAttempt {
    /// The access token may be presented. Its refresh token is already
    /// committed to the ledger, or the IdP kept the previous one.
    Released(RefreshedAccess),
    /// No grant, or deletion won before release. No access token was released.
    Gone,
    /// The leader did not finish. Check the grant again on a later call;
    /// cancellation does not itself mean the grant is gone.
    Interrupted,
    /// The refresh token provably never reached the IdP. The grant is unchanged
    /// apart from an attempt version, and the caller may retry.
    NotSent,
    /// The IdP may have rotated the refresh token. `exhausted` means this was
    /// the one allowed retry and the grant has been deleted.
    Unknown { exhausted: bool },
    /// The IdP, or the access-token check, refused. The grant has been deleted.
    /// `error` is an OAuth error code or a fixed reason, never token material.
    Refused { error: String },
    /// The refresh token is stored, but the access token was not released
    /// because it could not be checked. The caller may retry the refresh.
    Unverified,
}

/// A ledger failure while refreshing. The message does not carry token material.
#[derive(Clone, Debug)]
pub struct RefreshGrantError {
    message: String,
}

impl std::fmt::Display for RefreshGrantError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RefreshGrantError {}

/// The IdP half of a refresh. [`Enrollment`] implements this; tests supply a
/// scripted exchange.
#[async_trait::async_trait]
pub trait RefreshExchange: Send + Sync {
    async fn exchange_refresh(
        &self,
        refresh_token: &str,
        auth: ClientAuthentication,
    ) -> Result<RefreshOutcome, RefreshFailure>;

    async fn revoke_refresh(
        &self,
        refresh_token: &str,
        auth: ClientAuthentication,
    ) -> Result<RevocationOutcome>;
}

/// Policy-neutral verification evidence returned alongside a released token.
///
/// These values describe what the verifier established; they do not grant
/// authority or change the decision to release the token.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct RefreshVerification {
    /// The authority snapshot generation used for verification, when known.
    pub authority_generation: Option<u64>,
    /// The verified access token's absolute Unix expiry time in seconds, when known.
    pub expires_at: Option<u64>,
    /// The absolute Unix time in seconds by which verification should be refreshed.
    pub revalidate_by: Option<u64>,
}

/// Decides whether a refreshed access token may be released. A definitive
/// refusal deletes the grant. An error does not: the refresh token is already
/// stored, and the caller may retry the check with a new access token.
#[async_trait::async_trait]
pub trait RefreshedAccessCheck: Send + Sync {
    async fn accept_refreshed_access(
        &self,
        binding: &GrantBinding,
        access_token: &str,
    ) -> Result<bool>;

    /// Verify a refreshed token and return optional policy-neutral evidence.
    /// The refresh flow treats this method as authoritative. Its default
    /// implementation delegates to `accept_refreshed_access`, preserving
    /// compatibility with existing checks: `true` maps to empty evidence,
    /// `false` to a definitive refusal, and errors retain their retryable
    /// semantics.
    async fn verify_refreshed_access(
        &self,
        binding: &GrantBinding,
        access_token: &str,
    ) -> Result<Option<RefreshVerification>> {
        self.accept_refreshed_access(binding, access_token)
            .await
            .map(|accepted| accepted.then(RefreshVerification::default))
    }
}

#[async_trait::async_trait]
impl RefreshExchange for Enrollment {
    async fn exchange_refresh(
        &self,
        refresh_token: &str,
        auth: ClientAuthentication,
    ) -> Result<RefreshOutcome, RefreshFailure> {
        Enrollment::refresh(self, refresh_token, auth).await
    }

    async fn revoke_refresh(
        &self,
        refresh_token: &str,
        auth: ClientAuthentication,
    ) -> Result<RevocationOutcome> {
        Enrollment::revoke_refresh_token(self, refresh_token, auth).await
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct FlightKey {
    alias: String,
    device_id: String,
}

struct FlightSlot {
    expected_binding: Option<GrantBinding>,
    waiters: Vec<tokio::sync::oneshot::Sender<Result<RefreshAttempt, RefreshGrantError>>>,
}

/// Publishes the leader's result to waiters, including when the leader panics
/// after claiming the flight.
struct FlightGuard<'a> {
    refresher: &'a GrantRefresher,
    key: FlightKey,
    result: Option<Result<RefreshAttempt, RefreshGrantError>>,
}

impl Drop for FlightGuard<'_> {
    fn drop(&mut self) {
        let result = self
            .result
            .take()
            .unwrap_or(Ok(RefreshAttempt::Interrupted));
        self.refresher.finish_flight(&self.key, result);
    }
}

impl GrantRefresher {
    /// Claim refresh ownership for the ledger. Fails if it already has a
    /// refresher, even through another on-disk connection or process. Construct
    /// this once at the daemon lifetime boundary, not in a request handler.
    pub fn new(
        ledger: Arc<CertLedger>,
        secrets: Arc<SecretStore>,
    ) -> Result<Self, RefreshGrantError> {
        let owner = ledger.claim_refresh_owner().map_err(grant_error)?;
        Ok(Self {
            ledger,
            secrets,
            flights: Mutex::new(HashMap::new()),
            _owner: owner,
        })
    }

    /// Run `release` only while this refreshed token's exact grant version and
    /// the presented certificate are live in the ledger.
    pub fn release_to_device(
        &self,
        access: &RefreshedAccess,
        certificate_fingerprint: &str,
        release: impl FnOnce(),
    ) -> Result<bool, RefreshGrantError> {
        self.ledger
            .with_live_refresh_for_certificate(
                &access.stamp.binding.alias,
                &access.stamp.device_id,
                &access.stamp.grant_id,
                access.stamp.version,
                certificate_fingerprint,
                release,
            )
            .map_err(grant_error)
    }

    /// Refresh the grant `device_id` holds for `alias`.
    ///
    /// Concurrent calls for the same grant share the leader's result; waiters'
    /// `client` and `check` arguments are not used. The access token is released
    /// only when the grant is still the attempt's grant after storing rotation.
    ///
    /// Ledger transitions (including drop cleanup) use synchronous SQLite with
    /// a busy timeout. Account for that when wiring this into the async RPC path.
    pub async fn refresh<C, V>(
        &self,
        client: &C,
        check: &V,
        alias: &str,
        device_id: &str,
    ) -> Result<RefreshAttempt, RefreshGrantError>
    where
        C: RefreshExchange + ?Sized,
        V: RefreshedAccessCheck + ?Sized,
    {
        self.refresh_inner(client, check, alias, device_id, None)
            .await
    }

    /// Refresh the grant for `device_id` only when its stored binding exactly
    /// matches the already-admitted `binding`. The comparison happens before
    /// any attempt mutation or OAuth operation, including best-effort revoke.
    pub async fn refresh_bound<C, V>(
        &self,
        client: &C,
        check: &V,
        binding: &GrantBinding,
        device_id: &str,
    ) -> Result<RefreshAttempt, RefreshGrantError>
    where
        C: RefreshExchange + ?Sized,
        V: RefreshedAccessCheck + ?Sized,
    {
        self.refresh_inner(client, check, &binding.alias, device_id, Some(binding))
            .await
    }

    async fn refresh_inner<C, V>(
        &self,
        client: &C,
        check: &V,
        alias: &str,
        device_id: &str,
        expected_binding: Option<&GrantBinding>,
    ) -> Result<RefreshAttempt, RefreshGrantError>
    where
        C: RefreshExchange + ?Sized,
        V: RefreshedAccessCheck + ?Sized,
    {
        let key = FlightKey {
            alias: alias.to_owned(),
            device_id: device_id.to_owned(),
        };
        let waiting = {
            let mut flights = self.flights.lock();
            if let Some(slot) = flights.get_mut(&key) {
                if slot.expected_binding.as_ref() != expected_binding {
                    return Ok(RefreshAttempt::Interrupted);
                }
                let (tx, rx) = tokio::sync::oneshot::channel();
                slot.waiters.push(tx);
                Some(rx)
            } else {
                flights.insert(
                    key.clone(),
                    FlightSlot {
                        expected_binding: expected_binding.cloned(),
                        waiters: Vec::new(),
                    },
                );
                None
            }
        };
        if let Some(rx) = waiting {
            let result = rx.await.unwrap_or(Ok(RefreshAttempt::Interrupted));
            if let (Some(expected), Ok(RefreshAttempt::Released(access))) =
                (expected_binding, &result)
                && access.binding() != expected
            {
                return Ok(RefreshAttempt::Gone);
            }
            return result;
        }
        let mut flight = FlightGuard {
            refresher: self,
            key: key.clone(),
            result: None,
        };
        let result = self
            .refresh_leader(client, check, &key, expected_binding)
            .await;
        flight.result = Some(result.clone());
        result
    }

    async fn refresh_leader<C, V>(
        &self,
        client: &C,
        check: &V,
        key: &FlightKey,
        expected_binding: Option<&GrantBinding>,
    ) -> Result<RefreshAttempt, RefreshGrantError>
    where
        C: RefreshExchange + ?Sized,
        V: RefreshedAccessCheck + ?Sized,
    {
        let Some(stored) = self
            .ledger
            .load_refresh_grant(&key.alias, &key.device_id)
            .map_err(grant_error)?
        else {
            return Ok(RefreshAttempt::Gone);
        };
        if expected_binding.is_some_and(|expected| stored.sealed().binding() != expected) {
            return Ok(RefreshAttempt::Gone);
        }
        // We hold the ledger's exclusive refresh ownership and this grant's
        // flight. Any remaining marker is from an attempt that stopped.
        if stored.in_flight() && stored.uncertain() {
            let deleted = self
                .ledger
                .delete_refresh_grant_at(
                    &key.alias,
                    &key.device_id,
                    stored.grant_id(),
                    stored.version(),
                )
                .map_err(grant_error)?;
            if !deleted {
                return Ok(RefreshAttempt::Gone);
            }
            match stored.sealed().unseal(&self.secrets) {
                Ok(token) => {
                    revoke_best_effort(client, token.as_str(), stored.sealed().client_auth()).await;
                }
                Err(_) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                        "could not unseal exhausted refresh grant for revocation"
                    );
                }
            }
            return Ok(RefreshAttempt::Unknown { exhausted: true });
        }
        let kind = if stored.in_flight() {
            RefreshBegin::Takeover
        } else if stored.uncertain() {
            RefreshBegin::Retry
        } else {
            RefreshBegin::Fresh
        };
        let Some(attempt_version) = self
            .ledger
            .begin_refresh_attempt(
                &key.alias,
                &key.device_id,
                stored.grant_id(),
                stored.version(),
                kind,
            )
            .map_err(grant_error)?
        else {
            return Ok(RefreshAttempt::Gone);
        };
        let mut attempt = AttemptGuard {
            ledger: Arc::clone(&self.ledger),
            alias: key.alias.clone(),
            device_id: key.device_id.clone(),
            grant_id: stored.grant_id().to_owned(),
            version: attempt_version,
            retrying: kind != RefreshBegin::Fresh,
            sent: false,
            settled: false,
        };
        self.drive(client, check, &stored, &mut attempt).await
    }

    async fn drive<C, V>(
        &self,
        client: &C,
        check: &V,
        stored: &StoredRefreshGrant,
        attempt: &mut AttemptGuard,
    ) -> Result<RefreshAttempt, RefreshGrantError>
    where
        C: RefreshExchange + ?Sized,
        V: RefreshedAccessCheck + ?Sized,
    {
        let presented = stored.sealed().unseal(&self.secrets).map_err(grant_error)?;
        if presented.trim().is_empty() {
            return Ok(refusal(attempt.discard()?, "empty_refresh_token"));
        }
        let auth = stored.sealed().client_auth();
        attempt.sent = true;
        let outcome = client.exchange_refresh(presented.as_str(), auth).await;
        match outcome {
            Err(RefreshFailure::NotSent(_)) => {
                let cleared = self
                    .ledger
                    .clear_refresh_in_flight(
                        &attempt.alias,
                        &attempt.device_id,
                        &attempt.grant_id,
                        attempt.version,
                    )
                    .map_err(grant_error)?;
                attempt.settled = true;
                Ok(if cleared {
                    RefreshAttempt::NotSent
                } else {
                    RefreshAttempt::Gone
                })
            }
            Err(RefreshFailure::Unknown(_)) => {
                let result = self.unknown_outcome(attempt)?;
                if result == (RefreshAttempt::Unknown { exhausted: true }) {
                    revoke_best_effort(client, presented.as_str(), auth).await;
                }
                Ok(result)
            }
            Ok(RefreshOutcome::Refused(answer)) => {
                let deleted = attempt.discard();
                revoke_best_effort(client, presented.as_str(), auth).await;
                Ok(refusal(deleted?, &safe_oauth_error(&answer.error)))
            }
            Ok(RefreshOutcome::Granted(token)) => {
                let access_token = Zeroizing::new(token.access_token);
                let rotated = token
                    .refresh_token
                    .map(Zeroizing::new)
                    .filter(|value| !value.trim().is_empty());
                let sealed_token = if let Some(rotated) = rotated.as_ref() {
                    match seal_rotated(stored.sealed(), rotated.as_str(), &self.secrets) {
                        Ok(sealed) => sealed,
                        Err(error) => {
                            let deleted = attempt.discard();
                            revoke_best_effort(client, rotated.as_str(), auth).await;
                            deleted?;
                            return Err(error);
                        }
                    }
                } else {
                    stored.sealed().sealed_refresh_token().to_owned()
                };
                let Some(committed) = self
                    .ledger
                    .commit_refresh_attempt(
                        &attempt.alias,
                        &attempt.device_id,
                        &attempt.grant_id,
                        attempt.version,
                        &sealed_token,
                    )
                    .map_err(grant_error)?
                else {
                    attempt.settled = true;
                    let live = rotated.as_ref().unwrap_or(&presented);
                    revoke_best_effort(client, live.as_str(), auth).await;
                    return Ok(RefreshAttempt::Gone);
                };
                // The rotation is committed. A drop from here must not mark
                // the grant uncertain; a later refusal deletes explicitly.
                attempt.settled = true;
                attempt.version = committed;
                let (rejection, verification) = if access_token.trim().is_empty() {
                    (Some("empty_access_token"), RefreshVerification::default())
                } else {
                    match check
                        .verify_refreshed_access(stored.sealed().binding(), &access_token)
                        .await
                    {
                        Ok(Some(verification)) => (None, verification),
                        Ok(None) => (
                            Some("access_token_rejected"),
                            RefreshVerification::default(),
                        ),
                        Err(_) => return Ok(RefreshAttempt::Unverified),
                    }
                };
                if let Some(reason) = rejection {
                    let deleted = attempt.discard();
                    let live = rotated.as_ref().unwrap_or(&presented);
                    revoke_best_effort(client, live.as_str(), auth).await;
                    return Ok(refusal(deleted?, reason));
                }
                let still_ours = self
                    .ledger
                    .load_refresh_grant(&attempt.alias, &attempt.device_id)
                    .map_err(grant_error)?
                    .is_some_and(|current| {
                        current.grant_id() == attempt.grant_id && current.version() == committed
                    });
                if !still_ours {
                    let live = rotated.as_ref().unwrap_or(&presented);
                    revoke_best_effort(client, live.as_str(), auth).await;
                    return Ok(RefreshAttempt::Gone);
                }
                Ok(RefreshAttempt::Released(RefreshedAccess {
                    access_token,
                    expires_in: token.expires_in,
                    verification,
                    stamp: Arc::new(RefreshStamp {
                        binding: stored.sealed().binding().clone(),
                        device_id: attempt.device_id.clone(),
                        grant_id: attempt.grant_id.clone(),
                        version: committed,
                    }),
                }))
            }
        }
    }

    fn unknown_outcome(
        &self,
        attempt: &mut AttemptGuard,
    ) -> Result<RefreshAttempt, RefreshGrantError> {
        if attempt.retrying {
            return Ok(if attempt.discard()? {
                RefreshAttempt::Unknown { exhausted: true }
            } else {
                RefreshAttempt::Gone
            });
        }
        let marked = self
            .ledger
            .mark_refresh_uncertain(
                &attempt.alias,
                &attempt.device_id,
                &attempt.grant_id,
                attempt.version,
            )
            .map_err(grant_error)?;
        attempt.settled = true;
        Ok(if marked {
            RefreshAttempt::Unknown { exhausted: false }
        } else {
            RefreshAttempt::Gone
        })
    }

    #[cfg(test)]
    fn testing_flight_waiters(&self, alias: &str, device_id: &str) -> usize {
        self.flights
            .lock()
            .get(&FlightKey {
                alias: alias.to_owned(),
                device_id: device_id.to_owned(),
            })
            .map(|slot| slot.waiters.len())
            .unwrap_or(0)
    }

    fn finish_flight(&self, key: &FlightKey, result: Result<RefreshAttempt, RefreshGrantError>) {
        let slot = self.flights.lock().remove(key);
        if let Some(slot) = slot {
            for waiter in slot.waiters {
                let _ = waiter.send(result.clone());
            }
        }
    }
}

/// Cleans an attempt that did not settle: a cancel or panic after the marker
/// was written. A request that was not sent leaves the grant as it was. A
/// sent request marks the one unknown outcome, or deletes the grant when that
/// outcome was already the retry.
struct AttemptGuard {
    ledger: Arc<CertLedger>,
    alias: String,
    device_id: String,
    grant_id: String,
    version: i64,
    retrying: bool,
    sent: bool,
    settled: bool,
}

impl AttemptGuard {
    fn discard(&mut self) -> Result<bool, RefreshGrantError> {
        let deleted = self
            .ledger
            .delete_refresh_grant_at(&self.alias, &self.device_id, &self.grant_id, self.version)
            .map_err(grant_error)?;
        self.settled = true;
        Ok(deleted)
    }
}

impl Drop for AttemptGuard {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let cleanup = if !self.sent {
            self.ledger.clear_refresh_in_flight(
                &self.alias,
                &self.device_id,
                &self.grant_id,
                self.version,
            )
        } else if self.retrying {
            // Cancellation cannot await an IdP revocation through the
            // borrowed exchange. Still remove the local grant synchronously.
            self.ledger.delete_refresh_grant_at(
                &self.alias,
                &self.device_id,
                &self.grant_id,
                self.version,
            )
        } else {
            self.ledger.mark_refresh_uncertain(
                &self.alias,
                &self.device_id,
                &self.grant_id,
                self.version,
            )
        };
        if cleanup.is_err() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                "could not settle interrupted refresh attempt; its marker remains for recovery"
            );
        }
    }
}

fn refusal(deleted: bool, error: &str) -> RefreshAttempt {
    if deleted {
        RefreshAttempt::Refused {
            error: error.to_owned(),
        }
    } else {
        RefreshAttempt::Gone
    }
}

fn seal_rotated(
    current: &SealedRefreshGrant,
    refresh_token: &str,
    store: &SecretStore,
) -> Result<String, RefreshGrantError> {
    let sealed = PendingGrant::new(
        current.binding().clone(),
        current.client_auth(),
        refresh_token.to_owned(),
        current.provider_incarnation().to_owned(),
    )
    .seal(store)
    .map_err(grant_error)?;
    Ok(sealed.sealed_refresh_token().to_owned())
}

fn grant_error(err: impl std::fmt::Display) -> RefreshGrantError {
    RefreshGrantError {
        message: err.to_string(),
    }
}

/// Keep an IdP error code, and nothing else. A description can echo the
/// request, so it is not returned.
fn safe_oauth_error(error: &str) -> String {
    let usable = !error.is_empty()
        && error.len() <= 64
        && error
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
    if usable {
        error.to_owned()
    } else {
        "oauth_error".to_owned()
    }
}

async fn revoke_best_effort<C>(client: &C, refresh_token: &str, auth: ClientAuthentication)
where
    C: RefreshExchange + ?Sized,
{
    if refresh_token.is_empty() {
        return;
    }
    if client.revoke_refresh(refresh_token, auth).await.is_err() {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
            "refresh grant revocation failed after the grant was dropped"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn binding(alias: &str, sub: &str) -> GrantBinding {
        GrantBinding {
            alias: alias.into(),
            issuer: "https://idp.example".into(),
            client_id: "zerocode-cli".into(),
            principal: PrincipalId::for_oidc("https://idp.example", sub),
        }
    }

    fn pending(sub: &str, token: &str) -> PendingGrant {
        PendingGrant::new(
            binding("corp", sub),
            ClientAuthentication::ClientSecretBasic,
            token.into(),
            "test-incarnation",
        )
    }

    const MINUTE: Duration = Duration::from_secs(60);

    #[test]
    fn a_held_grant_is_claimed_once_by_its_own_access_token() {
        let grants = PendingGrants::default();
        assert!(grants.hold("at-1", pending("alice", "rt-1"), MINUTE));
        // Another access token never reaches it.
        assert!(grants.claim("at-2", &binding("corp", "alice")).is_none());
        let claimed = grants.claim("at-1", &binding("corp", "alice")).unwrap();
        assert_eq!(claimed.binding(), &binding("corp", "alice"));
        assert_eq!(claimed.refresh_token.as_str(), "rt-1");
        // Claimed means gone.
        assert!(grants.claim("at-1", &binding("corp", "alice")).is_none());
    }

    #[test]
    fn two_devices_signing_in_as_one_person_each_claim_only_their_own_grant() {
        // Issuer and sub alone cannot tell the two logins apart; their access
        // tokens can.
        let grants = PendingGrants::default();
        assert!(grants.hold("at-laptop", pending("alice", "rt-laptop"), MINUTE));
        assert!(grants.hold("at-phone", pending("alice", "rt-phone"), MINUTE));
        let phone = grants.claim("at-phone", &binding("corp", "alice")).unwrap();
        let laptop = grants
            .claim("at-laptop", &binding("corp", "alice"))
            .unwrap();
        assert_eq!(phone.refresh_token.as_str(), "rt-phone");
        assert_eq!(laptop.refresh_token.as_str(), "rt-laptop");
    }

    #[test]
    fn a_claim_for_another_provider_or_principal_gets_nothing_and_spends_the_grant() {
        let presented = [
            binding("corp", "mallory"),
            binding("other", "alice"),
            GrantBinding {
                issuer: "https://elsewhere.example".into(),
                ..binding("corp", "alice")
            },
            GrantBinding {
                client_id: "another-client".into(),
                ..binding("corp", "alice")
            },
        ];
        for presented in presented {
            let grants = PendingGrants::default();
            assert!(grants.hold("at-1", pending("alice", "rt-1"), MINUTE));
            assert!(grants.claim("at-1", &presented).is_none(), "{presented:?}");
            // A mismatched claim fails closed: the grant does not wait for a
            // second attempt.
            assert!(grants.claim("at-1", &binding("corp", "alice")).is_none());
        }
    }

    #[test]
    fn an_elapsed_absolute_deadline_never_stages_a_grant() {
        let grants = PendingGrants::default();
        assert!(!grants.hold_until("at", pending("alice", "rt"), Instant::now()));
        assert!(grants.held.lock().is_empty());
    }

    #[test]
    fn an_unclaimed_grant_expires_without_attaching_to_anything() {
        let grants = PendingGrants::default();
        assert!(grants.hold("at-1", pending("alice", "rt-1"), Duration::from_millis(20)));
        std::thread::sleep(Duration::from_millis(40));
        assert!(grants.claim("at-1", &binding("corp", "alice")).is_none());
        assert_eq!(grants.len(), 0);
    }

    #[test]
    fn sweeping_drops_expired_entries_without_a_claim() {
        let grants = PendingGrants::default();
        assert!(grants.hold("at-live", pending("alice", "rt-live"), MINUTE));
        // An entry left behind by a sign-in whose certificate request never
        // came. `len` already filters it out, so without a sweep it keeps its
        // refresh token in memory until another sign-in happens to prune.
        grants.held.lock().insert(
            token_key("at-old"),
            HeldGrant {
                grant: pending("alice", "rt-old"),
                expires_at: Instant::now(),
            },
        );
        assert_eq!(grants.held.lock().len(), 2);
        assert_eq!(grants.len(), 1);

        grants.sweep_expired();

        let held = grants.held.lock();
        assert_eq!(held.len(), 1);
        assert!(!held.contains_key(&token_key("at-old")));
        assert!(held.contains_key(&token_key("at-live")));
        drop(held);

        // The live grant is untouched and still claimable.
        let claimed = grants.claim("at-live", &binding("corp", "alice")).unwrap();
        assert_eq!(claimed.refresh_token.as_str(), "rt-live");
    }

    #[test]
    fn a_grant_is_held_no_longer_than_the_ceiling() {
        assert_eq!(
            pending_lifetime(Some(30), Duration::from_secs(600)),
            Duration::from_secs(30)
        );
        assert_eq!(
            pending_lifetime(Some(900), Duration::from_secs(600)),
            Duration::from_secs(600)
        );
        assert_eq!(
            pending_lifetime(None, Duration::from_secs(600)),
            Duration::from_secs(600)
        );
        assert_eq!(
            pending_lifetime(Some(u64::MAX), Duration::from_secs(u64::MAX)),
            MAX_PENDING_GRANT_LIFETIME
        );
        assert_eq!(pending_lifetime(Some(0), MINUTE), Duration::ZERO);
    }

    #[test]
    fn a_zero_lifetime_or_a_reused_access_token_holds_nothing() {
        let grants = PendingGrants::default();
        assert!(!grants.hold("at-1", pending("alice", "rt-1"), Duration::ZERO));
        assert_eq!(grants.len(), 0);

        // The same access token offered twice is ambiguous: neither refresh
        // token is held.
        assert!(grants.hold("at-1", pending("alice", "rt-1"), MINUTE));
        assert!(!grants.hold("at-1", pending("alice", "rt-2"), MINUTE));
        assert!(grants.claim("at-1", &binding("corp", "alice")).is_none());
    }

    #[test]
    fn pending_grants_are_bounded() {
        let grants = PendingGrants::default();
        for i in 0..MAX_PENDING_GRANTS {
            assert!(grants.hold(&format!("at-{i}"), pending("alice", "rt"), MINUTE));
        }
        assert!(!grants.hold("at-overflow", pending("alice", "rt"), MINUTE));
        // Expired entries make room again.
        let grants = PendingGrants::default();
        for i in 0..MAX_PENDING_GRANTS {
            assert!(grants.hold(
                &format!("at-{i}"),
                pending("alice", "rt"),
                Duration::from_millis(10)
            ));
        }
        std::thread::sleep(Duration::from_millis(30));
        assert!(grants.hold("at-next", pending("alice", "rt"), MINUTE));
    }

    #[test]
    fn grants_never_print_token_material() {
        let grants = PendingGrants::default();
        assert!(grants.hold("raw-access", pending("alice", "raw-refresh"), MINUTE));
        let claimed = grants
            .claim("raw-access", &binding("corp", "alice"))
            .unwrap();
        let printed = format!("{claimed:?} {grants:?}");
        assert!(!printed.contains("raw-refresh"), "{printed}");
        assert!(!printed.contains("raw-access"), "{printed}");

        let dir = tempfile::TempDir::new().unwrap();
        let sealed = claimed.seal(&SecretStore::new(dir.path(), true)).unwrap();
        let printed = format!("{sealed:?}");
        assert!(!printed.contains("raw-refresh"), "{printed}");
    }

    #[test]
    fn sealing_encrypts_and_unsealing_recovers_the_refresh_token() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = SecretStore::new(dir.path(), true);
        let sealed = pending("alice", "rt-1").seal(&store).unwrap();
        assert!(SecretStore::is_secure_encrypted(
            sealed.sealed_refresh_token()
        ));
        assert!(!sealed.sealed_refresh_token().contains("rt-1"));
        assert_eq!(sealed.binding(), &binding("corp", "alice"));
        assert_eq!(
            sealed.client_auth(),
            ClientAuthentication::ClientSecretBasic
        );
        assert_eq!(sealed.unseal(&store).unwrap().as_str(), "rt-1");
    }

    #[test]
    fn a_refresh_token_is_never_sealed_in_plaintext() {
        // With secrets encryption turned off the store hands the plaintext
        // back; a grant must then not be produced at all.
        let dir = tempfile::TempDir::new().unwrap();
        let err = pending("alice", "rt-1")
            .seal(&SecretStore::new(dir.path(), false))
            .unwrap_err();
        assert!(!format!("{err:#}").contains("rt-1"));
        // And a stored value that is not sealed is refused on the way out.
        let store = SecretStore::new(dir.path(), true);
        let tampered = SealedRefreshGrant::from_stored(
            binding("corp", "alice"),
            ClientAuthentication::ClientSecretBasic,
            "rt-plain".into(),
            "test-incarnation".into(),
        );
        assert!(tampered.unseal(&store).is_err());
    }

    #[test]
    fn concurrent_claims_hand_a_grant_to_at_most_one_caller() {
        let grants = Arc::new(PendingGrants::default());
        assert!(grants.hold("at-1", pending("alice", "rt-1"), MINUTE));
        let winners: usize = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let grants = Arc::clone(&grants);
                    scope.spawn(move || grants.claim("at-1", &binding("corp", "alice")).is_some())
                })
                .collect();
            handles
                .into_iter()
                .map(|h| usize::from(h.join().unwrap()))
                .sum()
        });
        assert_eq!(winners, 1);
    }
}

#[cfg(test)]
mod machine {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use super::super::enrollment::{EnrolledToken, RefreshFailure, RefreshOutcome, RefreshRefusal};
    use super::*;
    use crate::security::cert_ledger::{
        CertLedger, CertStatus, LedgerEntry, RefreshProviderBinding,
    };

    struct Script {
        calls: Mutex<Vec<(String, ClientAuthentication)>>,
        results: Mutex<VecDeque<Result<RefreshOutcome, RefreshFailure>>>,
        revoked: Mutex<Vec<String>>,
        on_exchange: Mutex<Option<Box<dyn Fn() + Send>>>,
        entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        hold: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    impl Script {
        fn new(results: Vec<Result<RefreshOutcome, RefreshFailure>>) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                results: Mutex::new(results.into()),
                revoked: Mutex::new(Vec::new()),
                on_exchange: Mutex::new(None),
                entered: Mutex::new(None),
                hold: Mutex::new(None),
            }
        }

        fn calls(&self) -> Vec<(String, ClientAuthentication)> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl RefreshExchange for Script {
        async fn exchange_refresh(
            &self,
            refresh_token: &str,
            auth: ClientAuthentication,
        ) -> Result<RefreshOutcome, RefreshFailure> {
            self.calls
                .lock()
                .unwrap()
                .push((refresh_token.to_owned(), auth));
            if let Some(hook) = self.on_exchange.lock().unwrap().take() {
                hook();
            }
            if let Some(entered) = self.entered.lock().unwrap().take() {
                let _ = entered.send(());
            }
            let hold = self.hold.lock().unwrap().take();
            if let Some(hold) = hold {
                let _ = hold.await;
            }
            self.results
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted refresh result")
        }

        async fn revoke_refresh(
            &self,
            refresh_token: &str,
            _auth: ClientAuthentication,
        ) -> Result<RevocationOutcome> {
            self.revoked.lock().unwrap().push(refresh_token.to_owned());
            Ok(RevocationOutcome::Revoked)
        }
    }

    struct AcceptAll;

    #[async_trait::async_trait]
    impl RefreshedAccessCheck for AcceptAll {
        async fn accept_refreshed_access(
            &self,
            _binding: &GrantBinding,
            _access_token: &str,
        ) -> Result<bool> {
            Ok(true)
        }
    }

    struct WithVerification;

    #[async_trait::async_trait]
    impl RefreshedAccessCheck for WithVerification {
        async fn accept_refreshed_access(
            &self,
            _binding: &GrantBinding,
            _access_token: &str,
        ) -> Result<bool> {
            Ok(true)
        }

        async fn verify_refreshed_access(
            &self,
            _binding: &GrantBinding,
            _access_token: &str,
        ) -> Result<Option<RefreshVerification>> {
            Ok(Some(RefreshVerification {
                authority_generation: Some(7),
                expires_at: Some(1_800_000_000),
                revalidate_by: Some(1_799_999_000),
            }))
        }
    }

    struct RejectAll;

    #[async_trait::async_trait]
    impl RefreshedAccessCheck for RejectAll {
        async fn accept_refreshed_access(
            &self,
            _binding: &GrantBinding,
            _access_token: &str,
        ) -> Result<bool> {
            Ok(false)
        }
    }

    struct DeleteDuringCheck(Arc<CertLedger>);

    #[async_trait::async_trait]
    impl RefreshedAccessCheck for DeleteDuringCheck {
        async fn accept_refreshed_access(
            &self,
            _binding: &GrantBinding,
            _access_token: &str,
        ) -> Result<bool> {
            assert!(self.0.delete_refresh_grant("corp", "dev_a")?);
            Ok(true)
        }
    }

    struct CheckFails;

    #[async_trait::async_trait]
    impl RefreshedAccessCheck for CheckFails {
        async fn accept_refreshed_access(
            &self,
            _binding: &GrantBinding,
            _access_token: &str,
        ) -> Result<bool> {
            anyhow::bail!("verifier unavailable")
        }
    }

    struct ExpectStored {
        ledger: Arc<CertLedger>,
        secrets: Arc<SecretStore>,
        refresh_token: String,
    }

    #[async_trait::async_trait]
    impl RefreshedAccessCheck for ExpectStored {
        async fn accept_refreshed_access(
            &self,
            _binding: &GrantBinding,
            _access_token: &str,
        ) -> Result<bool> {
            let stored = self
                .ledger
                .load_refresh_grant("corp", "dev_a")?
                .expect("rotation is stored before the access token is released");
            assert_eq!(
                stored.sealed().unseal(&self.secrets)?.as_str(),
                self.refresh_token
            );
            assert!(!stored.in_flight());
            assert!(!stored.uncertain());
            Ok(true)
        }
    }

    fn now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    struct Harness {
        ledger: Arc<CertLedger>,
        secrets: Arc<SecretStore>,
        refresher: GrantRefresher,
        root: tempfile::TempDir,
    }

    impl Harness {
        fn new(refresh_token: &str) -> Self {
            let keys = tempfile::tempdir().unwrap();
            let ledger = CertLedger::open_in_memory(None).unwrap();
            Self::with_ledger(refresh_token, keys, ledger)
        }

        fn on_disk(refresh_token: &str) -> Self {
            let keys = tempfile::tempdir().unwrap();
            let ledger = CertLedger::open(keys.path(), None).unwrap();
            Self::with_ledger(refresh_token, keys, ledger)
        }

        fn with_ledger(refresh_token: &str, keys: tempfile::TempDir, ledger: CertLedger) -> Self {
            let secrets = Arc::new(SecretStore::new(keys.path(), true));
            let ledger = Arc::new(ledger);
            ledger
                .reconcile_refresh_provider_bindings(&[RefreshProviderBinding {
                    alias: "corp".into(),
                    issuer: "https://idp.example".into(),
                    client_id: "zerocode-cli".into(),
                }])
                .unwrap();
            let incarnation = ledger
                .lookup_refresh_provider_binding(&RefreshProviderBinding {
                    alias: "corp".into(),
                    issuer: "https://idp.example".into(),
                    client_id: "zerocode-cli".into(),
                })
                .unwrap()
                .unwrap();
            let grant = PendingGrant::new(
                GrantBinding {
                    alias: "corp".into(),
                    issuer: "https://idp.example".into(),
                    client_id: "zerocode-cli".into(),
                    principal: zeroclaw_api::principal::PrincipalId::for_oidc(
                        "https://idp.example",
                        "alice",
                    ),
                },
                ClientAuthentication::ClientSecretPost,
                refresh_token.to_owned(),
                incarnation,
            )
            .seal(&secrets)
            .unwrap();
            ledger
                .record_issued_with_refresh_grant(
                    &LedgerEntry {
                        device_id: "dev_a".into(),
                        fingerprint: "fp1".into(),
                        not_before: now() - 60,
                        not_after: now() + 86_400,
                        status: CertStatus::Active,
                        token_hash: String::new(),
                        actor: "operator".into(),
                        issued_at: now(),
                    },
                    &grant,
                )
                .unwrap();
            let refresher = GrantRefresher::new(Arc::clone(&ledger), Arc::clone(&secrets)).unwrap();
            Self {
                ledger,
                secrets,
                refresher,
                root: keys,
            }
        }

        fn stored_token(&self) -> Option<String> {
            self.ledger
                .load_refresh_grant("corp", "dev_a")
                .unwrap()
                .map(|grant| {
                    grant
                        .sealed()
                        .unseal(&self.secrets)
                        .unwrap()
                        .as_str()
                        .to_owned()
                })
        }
    }

    fn granted(access: &str, refresh: Option<&str>) -> Result<RefreshOutcome, RefreshFailure> {
        Ok(RefreshOutcome::Granted(Box::new(EnrolledToken {
            access_token: access.to_owned(),
            token_type: Some("Bearer".into()),
            refresh_token: refresh.map(str::to_owned),
            expires_in: Some(60),
        })))
    }

    fn refused(error: &str) -> Result<RefreshOutcome, RefreshFailure> {
        Ok(RefreshOutcome::Refused(RefreshRefusal {
            error: error.to_owned(),
            description: Some("rt-should-not-leak".into()),
        }))
    }

    fn unknown() -> Result<RefreshOutcome, RefreshFailure> {
        Err(RefreshFailure::Unknown(anyhow::Error::msg("no answer")))
    }

    fn not_sent() -> Result<RefreshOutcome, RefreshFailure> {
        Err(RefreshFailure::NotSent(anyhow::Error::msg(
            "connect failed",
        )))
    }

    #[tokio::test]
    async fn a_fenced_grant_is_not_loaded_or_sent_to_the_idp() {
        let harness = Harness::on_disk("rt-old");
        harness
            .ledger
            .prepare_refresh_provider_bindings(&[RefreshProviderBinding {
                alias: "corp".into(),
                issuer: "https://idp.example".into(),
                client_id: "replacement-client".into(),
            }])
            .unwrap();
        let script = Script::new(vec![granted("at-never-released", Some("rt-rotated"))]);
        let result = harness
            .refresher
            .refresh(&script, &AcceptAll, "corp", "dev_a")
            .await
            .unwrap();

        assert_eq!(result, RefreshAttempt::Gone);
        assert!(
            script.calls().is_empty(),
            "a fenced token must not reach the IdP"
        );
        assert!(
            harness
                .ledger
                .load_refresh_grant("corp", "dev_a")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            harness.ledger.sweep_retired_refresh_grants().unwrap(),
            0,
            "fenced outgoing ciphertext waits for finalization"
        );
    }

    #[tokio::test]
    async fn a_rotated_token_is_stored_before_the_access_token_is_released() {
        let harness = Harness::new("rt-old");
        let script = Script::new(vec![granted("at-new", Some("rt-new"))]);
        let check = ExpectStored {
            ledger: Arc::clone(&harness.ledger),
            secrets: Arc::clone(&harness.secrets),
            refresh_token: "rt-new".into(),
        };
        let attempt = harness
            .refresher
            .refresh(&script, &check, "corp", "dev_a")
            .await
            .unwrap();
        let RefreshAttempt::Released(access) = attempt else {
            panic!("expected release, got {attempt:?}");
        };
        assert_eq!(access.access_token(), "at-new");
        assert_eq!(access.expires_in(), Some(60));
        assert_eq!(harness.stored_token().as_deref(), Some("rt-new"));
        assert_eq!(script.calls()[0].0, "rt-old");
        assert_eq!(script.calls()[0].1, ClientAuthentication::ClientSecretPost);
        let printed = format!("{access:?}");
        assert!(!printed.contains("at-new"), "{printed}");
        assert!(!printed.contains("rt-new"), "{printed}");
    }

    #[tokio::test]
    async fn a_matching_bound_refresh_can_release_checked_access() {
        let harness = Harness::new("rt-old");
        let binding = harness
            .ledger
            .refresh_grant("corp", "dev_a")
            .unwrap()
            .unwrap()
            .binding()
            .clone();
        let script = Script::new(vec![granted("at-new", Some("rt-new"))]);
        let attempt = harness
            .refresher
            .refresh_bound(&script, &AcceptAll, &binding, "dev_a")
            .await
            .unwrap();
        let RefreshAttempt::Released(access) = attempt else {
            panic!("expected release, got {attempt:?}");
        };
        assert_eq!(access.verification().authority_generation, None);
        assert_eq!(access.verification().expires_at, None);
        assert_eq!(access.verification().revalidate_by, None);
        assert_eq!(script.calls().len(), 1);
        assert_eq!(harness.stored_token().as_deref(), Some("rt-new"));
    }

    #[tokio::test]
    async fn refreshed_access_carries_policy_neutral_verification_metadata() {
        let harness = Harness::new("rt-old");
        let script = Script::new(vec![granted("at-new", Some("rt-new"))]);
        let attempt = harness
            .refresher
            .refresh(&script, &WithVerification, "corp", "dev_a")
            .await
            .unwrap();
        let RefreshAttempt::Released(access) = attempt else {
            panic!("expected release, got {attempt:?}");
        };
        assert_eq!(access.verification().authority_generation, Some(7));
        assert_eq!(access.verification().expires_at, Some(1_800_000_000));
        assert_eq!(access.verification().revalidate_by, Some(1_799_999_000));
        let cloned = access.clone();
        assert_eq!(cloned.verification().authority_generation, Some(7));
        assert_eq!(cloned.verification().expires_at, Some(1_800_000_000));
        assert_eq!(cloned.verification().revalidate_by, Some(1_799_999_000));
    }

    #[tokio::test]
    async fn a_response_without_a_new_refresh_token_keeps_the_current_one() {
        let harness = Harness::new("rt-old");
        let script = Script::new(vec![granted("at-new", None)]);
        let attempt = harness
            .refresher
            .refresh(&script, &AcceptAll, "corp", "dev_a")
            .await
            .unwrap();
        assert!(matches!(attempt, RefreshAttempt::Released(_)));
        assert_eq!(harness.stored_token().as_deref(), Some("rt-old"));
        let stored = harness
            .ledger
            .load_refresh_grant("corp", "dev_a")
            .unwrap()
            .unwrap();
        assert!(!stored.in_flight());
        assert!(!stored.uncertain());
    }

    #[tokio::test]
    async fn every_oauth_refusal_deletes_the_grant_and_releases_nothing() {
        for error in ["invalid_grant", "invalid_client", "unauthorized_client"] {
            let harness = Harness::new("rt-old");
            let script = Script::new(vec![refused(error)]);
            let attempt = harness
                .refresher
                .refresh(&script, &AcceptAll, "corp", "dev_a")
                .await
                .unwrap();
            assert_eq!(
                attempt,
                RefreshAttempt::Refused {
                    error: error.to_owned()
                }
            );
            assert!(harness.stored_token().is_none());
            assert_eq!(script.revoked.lock().unwrap().as_slice(), ["rt-old"]);
            let printed = format!("{attempt:?}");
            assert!(!printed.contains("rt-should-not-leak"), "{printed}");
        }
    }

    #[tokio::test]
    async fn a_refresh_racing_a_deletion_stores_and_releases_nothing() {
        let harness = Harness::new("rt-old");
        let script = Script::new(vec![granted("at-new", Some("rt-rotated"))]);
        let ledger = Arc::clone(&harness.ledger);
        *script.on_exchange.lock().unwrap() = Some(Box::new(move || {
            assert!(ledger.delete_refresh_grant("corp", "dev_a").unwrap());
        }));
        let attempt = harness
            .refresher
            .refresh(&script, &AcceptAll, "corp", "dev_a")
            .await
            .unwrap();
        assert_eq!(attempt, RefreshAttempt::Gone);
        assert!(harness.stored_token().is_none());
        assert_eq!(script.revoked.lock().unwrap().as_slice(), ["rt-rotated"]);
    }

    #[tokio::test]
    async fn an_unknown_outcome_is_retried_once_and_does_not_loop() {
        let harness = Harness::new("rt-old");
        let script = Script::new(vec![
            unknown(),
            unknown(),
            granted("at-new", Some("rt-new")),
        ]);
        let first = harness
            .refresher
            .refresh(&script, &AcceptAll, "corp", "dev_a")
            .await
            .unwrap();
        assert_eq!(first, RefreshAttempt::Unknown { exhausted: false });
        let stored = harness
            .ledger
            .load_refresh_grant("corp", "dev_a")
            .unwrap()
            .unwrap();
        assert!(stored.uncertain());
        assert!(!stored.in_flight());
        assert_eq!(harness.stored_token().as_deref(), Some("rt-old"));

        let second = harness
            .refresher
            .refresh(&script, &AcceptAll, "corp", "dev_a")
            .await
            .unwrap();
        assert_eq!(second, RefreshAttempt::Unknown { exhausted: true });
        assert!(harness.stored_token().is_none());
        assert_eq!(script.revoked.lock().unwrap().as_slice(), ["rt-old"]);

        let third = harness
            .refresher
            .refresh(&script, &AcceptAll, "corp", "dev_a")
            .await
            .unwrap();
        assert_eq!(third, RefreshAttempt::Gone);
        assert_eq!(
            script.calls().len(),
            2,
            "the third attempt must not be sent"
        );
    }

    #[tokio::test]
    async fn a_never_sent_retry_does_not_consume_the_one_attempt() {
        let harness = Harness::new("rt-old");
        let script = Script::new(vec![
            unknown(),
            not_sent(),
            granted("at-new", Some("rt-new")),
        ]);
        assert!(matches!(
            harness
                .refresher
                .refresh(&script, &AcceptAll, "corp", "dev_a")
                .await
                .unwrap(),
            RefreshAttempt::Unknown { exhausted: false }
        ));
        assert!(matches!(
            harness
                .refresher
                .refresh(&script, &AcceptAll, "corp", "dev_a")
                .await
                .unwrap(),
            RefreshAttempt::NotSent
        ));
        let stored = harness
            .ledger
            .load_refresh_grant("corp", "dev_a")
            .unwrap()
            .unwrap();
        assert!(stored.uncertain());
        assert!(!stored.in_flight());
        let released = harness
            .refresher
            .refresh(&script, &AcceptAll, "corp", "dev_a")
            .await
            .unwrap();
        assert!(matches!(released, RefreshAttempt::Released(_)));
        assert_eq!(harness.stored_token().as_deref(), Some("rt-new"));
    }

    #[tokio::test]
    async fn a_restarted_in_flight_marker_is_one_retry() {
        let harness = Harness::on_disk("rt-old");
        harness
            .ledger
            .testing_set_refresh_attempt_flags("corp", "dev_a", true, false)
            .unwrap();
        drop(harness.refresher);
        let reopened = Arc::new(CertLedger::open(harness.root.path(), None).unwrap());
        let refresher = GrantRefresher::new(reopened, Arc::clone(&harness.secrets)).unwrap();
        let script = Script::new(vec![granted("at-new", Some("rt-new"))]);
        let attempt = refresher
            .refresh(&script, &AcceptAll, "corp", "dev_a")
            .await
            .unwrap();
        assert!(matches!(attempt, RefreshAttempt::Released(_)));
        assert_eq!(script.calls().len(), 1);
        assert_eq!(script.calls()[0].0, "rt-old");
        let stored = harness
            .ledger
            .load_refresh_grant("corp", "dev_a")
            .unwrap()
            .unwrap();
        assert!(!stored.in_flight());
        assert!(!stored.uncertain());
    }

    #[tokio::test]
    async fn a_restart_during_the_retry_deletes_the_grant_without_sending() {
        let harness = Harness::new("rt-old");
        harness
            .ledger
            .testing_set_refresh_attempt_flags("corp", "dev_a", true, true)
            .unwrap();
        let script = Script::new(vec![granted("at-new", Some("rt-new"))]);
        let attempt = harness
            .refresher
            .refresh(&script, &AcceptAll, "corp", "dev_a")
            .await
            .unwrap();
        assert_eq!(attempt, RefreshAttempt::Unknown { exhausted: true });
        assert!(script.calls().is_empty());
        assert!(harness.stored_token().is_none());
        assert_eq!(script.revoked.lock().unwrap().as_slice(), ["rt-old"]);
    }

    #[tokio::test]
    async fn a_bound_mismatch_does_not_touch_even_an_exhausted_grant() {
        let harness = Harness::new("rt-old");
        harness
            .ledger
            .testing_set_refresh_attempt_flags("corp", "dev_a", true, true)
            .unwrap();
        let before = harness
            .ledger
            .load_refresh_grant("corp", "dev_a")
            .unwrap()
            .unwrap();
        let mut other_binding = before.sealed().binding().clone();
        other_binding.principal =
            zeroclaw_api::principal::PrincipalId::for_oidc("https://idp.example", "mallory");
        let script = Script::new(vec![granted("at-never-released", Some("rt-rotated"))]);

        let attempt = harness
            .refresher
            .refresh_bound(&script, &AcceptAll, &other_binding, "dev_a")
            .await
            .unwrap();

        assert_eq!(attempt, RefreshAttempt::Gone);
        assert!(script.calls().is_empty(), "mismatch reached the IdP");
        assert!(
            script.revoked.lock().unwrap().is_empty(),
            "mismatch revoked a grant"
        );
        let after = harness
            .ledger
            .load_refresh_grant("corp", "dev_a")
            .unwrap()
            .unwrap();
        assert_eq!(after.grant_id(), before.grant_id());
        assert_eq!(after.version(), before.version());
        assert_eq!(after.in_flight(), before.in_flight());
        assert_eq!(after.uncertain(), before.uncertain());
        assert_eq!(after.sealed().binding(), before.sealed().binding());
        assert_eq!(harness.stored_token().as_deref(), Some("rt-old"));
    }

    #[tokio::test]
    async fn a_second_refresh_owner_cannot_take_over_a_live_attempt() {
        for (in_flight, uncertain) in [(false, false), (false, true), (true, false)] {
            let harness = Harness::on_disk("rt-old");
            harness
                .ledger
                .testing_set_refresh_attempt_flags("corp", "dev_a", in_flight, uncertain)
                .unwrap();
            let script = Script::new(vec![granted("at-new", Some("rt-new"))]);
            let (release, hold) = tokio::sync::oneshot::channel();
            *script.hold.lock().unwrap() = Some(hold);
            let mut first = Box::pin(
                harness
                    .refresher
                    .refresh(&script, &AcceptAll, "corp", "dev_a"),
            );
            assert!(futures_util::poll!(&mut first).is_pending());
            assert_eq!(script.calls().len(), 1);

            // A request-scoped open is still allowed; it cannot claim refresh
            // ownership, even if its handle differs from the current owner's.
            let reopened = Arc::new(CertLedger::open(harness.root.path(), None).unwrap());
            for ledger in [&harness.ledger, &reopened] {
                let rival = GrantRefresher::new(Arc::clone(ledger), Arc::clone(&harness.secrets));
                assert!(
                    matches!(rival, Err(error) if error.to_string().contains("already has a refresh owner"))
                );
            }
            assert_eq!(harness.stored_token().as_deref(), Some("rt-old"));
            release.send(()).unwrap();
            assert!(matches!(first.await.unwrap(), RefreshAttempt::Released(_)));
            assert_eq!(script.calls().len(), 1);
            assert!(script.revoked.lock().unwrap().is_empty());
            assert_eq!(harness.stored_token().as_deref(), Some("rt-new"));

            drop(harness.refresher);
            assert!(GrantRefresher::new(reopened, Arc::clone(&harness.secrets)).is_ok());
        }
    }

    #[test]
    fn dropping_an_unsent_attempt_clears_only_the_in_flight_marker() {
        let harness = Harness::new("rt-old");
        let rival = GrantRefresher::new(Arc::clone(&harness.ledger), Arc::clone(&harness.secrets));
        assert!(
            rival.is_err(),
            "an in-memory ledger also admits only one owner"
        );
        for uncertain in [false, true] {
            harness
                .ledger
                .testing_set_refresh_attempt_flags("corp", "dev_a", true, uncertain)
                .unwrap();
            let stored = harness
                .ledger
                .load_refresh_grant("corp", "dev_a")
                .unwrap()
                .unwrap();
            drop(AttemptGuard {
                ledger: Arc::clone(&harness.ledger),
                alias: "corp".into(),
                device_id: "dev_a".into(),
                grant_id: stored.grant_id().into(),
                version: stored.version(),
                retrying: uncertain,
                sent: false,
                settled: false,
            });
            let stored = harness
                .ledger
                .load_refresh_grant("corp", "dev_a")
                .unwrap()
                .unwrap();
            assert!(!stored.in_flight());
            assert_eq!(stored.uncertain(), uncertain);
            assert_eq!(harness.stored_token().as_deref(), Some("rt-old"));
        }
    }

    #[tokio::test]
    async fn cancelling_the_leader_settles_the_marker_and_notifies_waiters() {
        for retry in [false, true] {
            let harness = Harness::new("rt-old");
            harness
                .ledger
                .testing_set_refresh_attempt_flags("corp", "dev_a", false, retry)
                .unwrap();
            let script = Script::new(vec![granted("at-new", Some("rt-new"))]);
            let (_release, hold) = tokio::sync::oneshot::channel();
            *script.hold.lock().unwrap() = Some(hold);
            let mut leader = Box::pin(
                harness
                    .refresher
                    .refresh(&script, &AcceptAll, "corp", "dev_a"),
            );
            assert!(futures_util::poll!(&mut leader).is_pending());
            let unused = Script::new(vec![]);
            let mut waiter = Box::pin(
                harness
                    .refresher
                    .refresh(&unused, &RejectAll, "corp", "dev_a"),
            );
            assert!(futures_util::poll!(&mut waiter).is_pending());
            drop(leader);
            assert_eq!(waiter.await.unwrap(), RefreshAttempt::Interrupted);
            assert!(unused.calls().is_empty());
            let stored = harness.ledger.load_refresh_grant("corp", "dev_a").unwrap();
            if retry {
                assert!(stored.is_none());
            } else {
                let stored = stored.unwrap();
                assert!(!stored.in_flight());
                assert!(stored.uncertain());
                assert_eq!(harness.stored_token().as_deref(), Some("rt-old"));
            }
        }
    }

    #[tokio::test]
    async fn a_matching_bound_call_is_interrupted_instead_of_joining_an_unbound_leader() {
        let harness = Arc::new(Harness::new("rt-old"));
        let script = Arc::new(Script::new(vec![granted("at-shared", Some("rt-new"))]));
        let binding = harness
            .ledger
            .refresh_grant("corp", "dev_a")
            .unwrap()
            .unwrap()
            .binding()
            .clone();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *script.entered.lock().unwrap() = Some(entered_tx);
        *script.hold.lock().unwrap() = Some(release_rx);

        let leader_harness = Arc::clone(&harness);
        let leader_script = Arc::clone(&script);
        let leader = zeroclaw_spawn::spawn!(async move {
            leader_harness
                .refresher
                .refresh(leader_script.as_ref(), &AcceptAll, "corp", "dev_a")
                .await
        });
        entered_rx.await.unwrap();
        let mut waiter = Box::pin(harness.refresher.refresh_bound(
            script.as_ref(),
            &AcceptAll,
            &binding,
            "dev_a",
        ));
        let waiter_poll = futures_util::poll!(&mut waiter);
        let waiter_returned_while_leader_paused = waiter_poll.is_ready();
        let waiter_initial_result = match waiter_poll {
            std::task::Poll::Ready(result) => Some(result),
            std::task::Poll::Pending => None,
        };
        let waiters_while_leader_paused = harness.refresher.testing_flight_waiters("corp", "dev_a");
        release_tx.send(()).unwrap();

        assert!(matches!(
            leader.await.unwrap().unwrap(),
            RefreshAttempt::Released(_)
        ));
        let waiter_result = match waiter_initial_result {
            Some(result) => result.unwrap(),
            None => waiter.await.unwrap(),
        };
        assert!(waiter_returned_while_leader_paused);
        assert_eq!(waiters_while_leader_paused, 0);
        assert_eq!(waiter_result, RefreshAttempt::Interrupted);
        assert_eq!(script.calls().len(), 1);
    }

    #[tokio::test]
    async fn bound_waiters_coalesce_only_with_the_same_binding() {
        let harness = Arc::new(Harness::new("rt-old"));
        let script = Arc::new(Script::new(vec![granted("at-shared", Some("rt-new"))]));
        let binding = harness
            .ledger
            .refresh_grant("corp", "dev_a")
            .unwrap()
            .unwrap()
            .binding()
            .clone();
        let mut different_binding = binding.clone();
        different_binding.client_id = "different-client".into();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *script.entered.lock().unwrap() = Some(entered_tx);
        *script.hold.lock().unwrap() = Some(release_rx);

        let leader_harness = Arc::clone(&harness);
        let leader_script = Arc::clone(&script);
        let leader = zeroclaw_spawn::spawn!(async move {
            leader_harness
                .refresher
                .refresh_bound(leader_script.as_ref(), &AcceptAll, &binding, "dev_a")
                .await
        });
        entered_rx.await.unwrap();
        let first_waiter_binding = harness
            .ledger
            .refresh_grant("corp", "dev_a")
            .unwrap()
            .unwrap()
            .binding()
            .clone();
        let second_waiter_binding = first_waiter_binding.clone();
        let mut first_waiter = Box::pin(harness.refresher.refresh_bound(
            script.as_ref(),
            &AcceptAll,
            &first_waiter_binding,
            "dev_a",
        ));
        assert!(
            futures_util::poll!(&mut first_waiter).is_pending(),
            "first matching waiter unexpectedly completed before leader release"
        );
        assert_eq!(
            harness.refresher.testing_flight_waiters("corp", "dev_a"),
            1,
            "first matching waiter was not registered"
        );
        let mut second_waiter = Box::pin(harness.refresher.refresh_bound(
            script.as_ref(),
            &AcceptAll,
            &second_waiter_binding,
            "dev_a",
        ));
        assert!(
            futures_util::poll!(&mut second_waiter).is_pending(),
            "second matching waiter unexpectedly completed before leader release"
        );
        assert_eq!(
            harness.refresher.testing_flight_waiters("corp", "dev_a"),
            2,
            "both matching waiters were not registered"
        );
        let mut different = Box::pin(harness.refresher.refresh_bound(
            script.as_ref(),
            &AcceptAll,
            &different_binding,
            "dev_a",
        ));
        let different_poll = futures_util::poll!(&mut different);
        let different_returned_while_leader_paused = different_poll.is_ready();
        let different_initial_result = match different_poll {
            std::task::Poll::Ready(result) => Some(result),
            std::task::Poll::Pending => None,
        };
        let waiters_while_leader_paused = harness.refresher.testing_flight_waiters("corp", "dev_a");
        release_tx.send(()).unwrap();

        assert!(matches!(
            leader.await.unwrap().unwrap(),
            RefreshAttempt::Released(_)
        ));
        assert!(matches!(
            first_waiter.await.unwrap(),
            RefreshAttempt::Released(_)
        ));
        assert!(matches!(
            second_waiter.await.unwrap(),
            RefreshAttempt::Released(_)
        ));
        let different_result = match different_initial_result {
            Some(result) => result.unwrap(),
            None => different.await.unwrap(),
        };
        assert!(different_returned_while_leader_paused);
        assert_eq!(different_result, RefreshAttempt::Interrupted);
        assert_eq!(waiters_while_leader_paused, 2);
        assert_eq!(script.calls().len(), 1);
    }

    #[tokio::test]
    async fn concurrent_refreshes_of_one_grant_send_one_request() {
        let harness = Arc::new(Harness::new("rt-old"));
        let script = Arc::new(Script::new(vec![granted("at-shared", Some("rt-new"))]));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *script.entered.lock().unwrap() = Some(entered_tx);
        *script.hold.lock().unwrap() = Some(release_rx);

        let leader_harness = Arc::clone(&harness);
        let leader_script = Arc::clone(&script);
        let leader = zeroclaw_spawn::spawn!(async move {
            leader_harness
                .refresher
                .refresh(leader_script.as_ref(), &AcceptAll, "corp", "dev_a")
                .await
        });
        entered_rx.await.unwrap();
        let waiter_harness = Arc::clone(&harness);
        let waiter_script = Arc::clone(&script);
        let waiter = zeroclaw_spawn::spawn!(async move {
            waiter_harness
                .refresher
                .refresh(waiter_script.as_ref(), &AcceptAll, "corp", "dev_a")
                .await
        });
        while harness.refresher.testing_flight_waiters("corp", "dev_a") == 0 {
            tokio::task::yield_now().await;
        }
        release_tx.send(()).unwrap();
        let leader = leader.await.unwrap().unwrap();
        let waiter = waiter.await.unwrap().unwrap();
        assert_eq!(script.calls().len(), 1);
        match (leader, waiter) {
            (RefreshAttempt::Released(left), RefreshAttempt::Released(right)) => {
                assert_eq!(left.access_token(), "at-shared");
                assert_eq!(right.access_token(), "at-shared");
            }
            other => panic!("both callers should share the release, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn release_to_device_fences_on_the_live_certificate_and_grant() {
        let harness = Harness::on_disk("rt-old");
        let other = CertLedger::open(harness.root.path(), None).unwrap();
        let script = Script::new(vec![granted("at-new", Some("rt-new"))]);
        let attempt = harness
            .refresher
            .refresh(&script, &AcceptAll, "corp", "dev_a")
            .await
            .unwrap();
        let RefreshAttempt::Released(access) = attempt else {
            panic!("expected release, got {attempt:?}");
        };
        let expected_binding = harness
            .ledger
            .refresh_grant("corp", "dev_a")
            .unwrap()
            .unwrap()
            .binding()
            .clone();
        assert_eq!(access.binding(), &expected_binding);

        let releases = std::cell::Cell::new(0);
        assert!(
            harness
                .refresher
                .release_to_device(&access, "fp1", || releases.set(releases.get() + 1))
                .unwrap()
        );
        assert_eq!(releases.get(), 1);

        assert!(other.delete_refresh_grant("corp", "dev_a").unwrap());
        assert!(
            !harness
                .refresher
                .release_to_device(&access, "fp1", || releases.set(releases.get() + 1))
                .unwrap()
        );
        assert_eq!(releases.get(), 1);

        let printed = format!("{access:?}");
        assert!(!printed.contains("dev_a"), "{printed}");
        assert!(!printed.contains("corp"), "{printed}");
    }

    #[tokio::test]
    async fn a_rejected_access_token_deletes_the_grant_and_is_not_released() {
        let harness = Harness::new("rt-old");
        let script = Script::new(vec![granted("at-foreign", Some("rt-rotated"))]);
        let attempt = harness
            .refresher
            .refresh(&script, &RejectAll, "corp", "dev_a")
            .await
            .unwrap();
        assert_eq!(
            attempt,
            RefreshAttempt::Refused {
                error: "access_token_rejected".into()
            }
        );
        assert!(harness.stored_token().is_none());
        assert_eq!(script.revoked.lock().unwrap().as_slice(), ["rt-rotated"]);
        assert!(!format!("{attempt:?}").contains("at-foreign"));
    }

    #[tokio::test]
    async fn deletion_during_access_check_prevents_release_after_commit() {
        let harness = Harness::new("rt-old");
        let script = Script::new(vec![granted("at-new", Some("rt-rotated"))]);
        let check = DeleteDuringCheck(Arc::clone(&harness.ledger));
        let attempt = harness
            .refresher
            .refresh(&script, &check, "corp", "dev_a")
            .await
            .unwrap();
        assert_eq!(attempt, RefreshAttempt::Gone);
        assert!(harness.stored_token().is_none());
        assert_eq!(script.revoked.lock().unwrap().as_slice(), ["rt-rotated"]);
    }

    #[tokio::test]
    async fn a_delete_error_is_not_reported_as_a_settled_refusal() {
        for response in [refused("invalid_grant"), granted("at-new", Some("rt-new"))] {
            let harness = Harness::on_disk("rt-old");
            let conn =
                rusqlite::Connection::open(harness.root.path().join("tls/ledger.db")).unwrap();
            conn.execute_batch(
                "CREATE TRIGGER reject_refresh_delete BEFORE DELETE ON refresh_grants
                 BEGIN SELECT RAISE(ABORT, 'test delete failure'); END;",
            )
            .unwrap();
            let script = Script::new(vec![response]);
            let error = harness
                .refresher
                .refresh(&script, &RejectAll, "corp", "dev_a")
                .await
                .unwrap_err();
            assert!(error.to_string().contains("compare-and-set refresh grant"));
            assert!(harness.stored_token().is_some());
            assert_eq!(script.revoked.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn an_unverifiable_access_token_is_not_released_and_keeps_the_rotation() {
        let harness = Harness::new("rt-old");
        let script = Script::new(vec![granted("at-new", Some("rt-new"))]);
        let attempt = harness
            .refresher
            .refresh(&script, &CheckFails, "corp", "dev_a")
            .await
            .unwrap();
        assert_eq!(attempt, RefreshAttempt::Unverified);
        assert_eq!(harness.stored_token().as_deref(), Some("rt-new"));
        assert!(script.revoked.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_lapsed_certificate_is_not_refreshed() {
        let harness = Harness::new("rt-old");
        harness.ledger.testing_expire_certificate("fp1").unwrap();
        let script = Script::new(vec![granted("at-new", Some("rt-new"))]);
        let attempt = harness
            .refresher
            .refresh(&script, &AcceptAll, "corp", "dev_a")
            .await
            .unwrap();
        assert_eq!(attempt, RefreshAttempt::Gone);
        assert!(script.calls().is_empty());
        assert!(harness.stored_token().is_none());
    }

    #[tokio::test]
    async fn a_request_that_never_reaches_the_idp_leaves_the_grant_usable() {
        let harness = Harness::new("rt-old");
        let script = Script::new(vec![not_sent(), granted("at-new", Some("rt-new"))]);
        assert!(matches!(
            harness
                .refresher
                .refresh(&script, &AcceptAll, "corp", "dev_a")
                .await
                .unwrap(),
            RefreshAttempt::NotSent
        ));
        let stored = harness
            .ledger
            .load_refresh_grant("corp", "dev_a")
            .unwrap()
            .unwrap();
        assert!(!stored.in_flight());
        assert!(!stored.uncertain());
        assert_eq!(harness.stored_token().as_deref(), Some("rt-old"));
        assert!(matches!(
            harness
                .refresher
                .refresh(&script, &AcceptAll, "corp", "dev_a")
                .await
                .unwrap(),
            RefreshAttempt::Released(_)
        ));
    }
}
