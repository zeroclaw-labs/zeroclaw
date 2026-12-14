//! Gateway-generation OIDC refresh-grant hand-off and device-code deadlines.
//!
//! The gateway records only the device code's deadline at authorization start.
//! A successful poll can then stage the paired refresh grant, without extending
//! the lifetime of that original sign-in.
//!
//! Nothing here holds a device code. An entry is keyed by a SHA-256 over the
//! length-delimited alias, issuer, effective client id, and device code, so a
//! leaked or dumped map reveals no credential.
//!
//! The store is bounded by [`MAX_PENDING_GRANTS`], the same ceiling the
//! security crate applies to pending refresh grants: a flood of sign-ins cannot grow
//! memory without limit, and past the bound a new deadline is simply not held.
//! Expired entries are pruned on insertion, consumption, and idle sweeps.
//!
//! A device code is expected to be polled successfully once. If the same code
//! under the same binding is remembered again while its entry is still live,
//! the two deadlines disagree and neither may be chosen: the entry becomes an
//! ambiguous tombstone lasting until the later of the two deadlines. A
//! tombstone is never claimed, and a further remember cannot revive it while
//! it is live. This fails closed instead of guessing.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use zeroclaw_api::principal::{ActorKind, AuthMethod};
use zeroclaw_config::schema::Config;
use zeroclaw_runtime::rpc::auth::OidcBinding;
use zeroclaw_security::security::auth_provider::{
    GrantBinding, MAX_PENDING_GRANTS, PendingGrant, PendingGrants,
    enrollment::{ClientAuthentication, EnrolledToken},
    pending_lifetime,
};
use zeroclaw_security::security::cert_ledger::{CertLedger, RefreshProviderBinding};
use zeroize::Zeroizing;

use crate::{AppState, principal_gate::GatewayInboundAuth};

#[cfg(test)]
tokio::task_local! {
    // Witness the gap between completed verification and acquiring the writer.
    pub(crate) static STAGING_VERIFIED: Arc<tokio::sync::Notify>;
}

pub(crate) struct RefreshHandoff {
    inbound: Arc<GatewayInboundAuth>,
    pub(crate) pending: PendingGrants,
    pub(crate) devices: DeviceDeadlines,
    #[cfg(test)]
    eligible_alias: Option<String>,
}

impl RefreshHandoff {
    pub(crate) fn new(inbound: Arc<GatewayInboundAuth>) -> Self {
        Self {
            inbound,
            pending: PendingGrants::default(),
            devices: DeviceDeadlines::default(),
            #[cfg(test)]
            eligible_alias: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(inbound: Arc<GatewayInboundAuth>, alias: &str) -> Self {
        Self {
            eligible_alias: Some(alias.to_owned()),
            ..Self::new(inbound)
        }
    }

    pub(crate) fn eligible(&self, config: &Config, alias: &str, binding: &OidcBinding) -> bool {
        config.secrets.encrypt
            && config.oidc.get(alias).is_some_and(|entry| {
                entry.issuer == binding.issuer
                    && entry.effective_client_id() == binding.client_id
                    && self.provider_opted_in(alias)
            })
    }

    // Production retention requires explicit per-provider opt-in.
    // Enabling secrets encryption alone does not authorize it.
    pub(crate) fn current_incarnation(
        &self,
        state: &AppState,
        alias: &str,
        binding: &OidcBinding,
    ) -> Option<String> {
        let config = state.config.read();
        if !self.eligible(&config, alias, binding) {
            return None;
        }
        let ledger = CertLedger::open_existing_for_refresh(&config.data_dir).ok()??;
        ledger
            .lookup_refresh_provider_binding(&RefreshProviderBinding {
                alias: alias.to_owned(),
                issuer: binding.issuer.clone(),
                client_id: binding.client_id.clone(),
            })
            .ok()?
    }

    fn provider_opted_in(&self, _alias: &str) -> bool {
        #[cfg(test)]
        if self.eligible_alias.as_deref() == Some(_alias) {
            return true;
        }
        false
    }

    pub(crate) async fn stage(
        &self,
        state: &AppState,
        alias: &str,
        binding: &OidcBinding,
        token: &mut EnrolledToken,
        client_auth: ClientAuthentication,
        deadline: Instant,
        provider_incarnation: &str,
    ) {
        let Some(mut refresh) = token.refresh_token.take().map(Zeroizing::new) else {
            return;
        };
        if refresh.trim().is_empty()
            || deadline <= Instant::now()
            || !self.eligible(&state.config.read(), alias, binding)
        {
            return;
        }
        let Ok(auth) = self
            .inbound
            .authenticate_bound(&token.access_token, &format!("oidc.{alias}"), binding)
            .await
        else {
            return;
        };
        if auth.principal.auth_method != AuthMethod::Oidc
            || auth.principal.actor != ActorKind::Human
        {
            return;
        }
        #[cfg(test)]
        let _ = STAGING_VERIFIED.try_with(|verified| verified.notify_one());
        // Serialize admission with configuration publication just as certificate
        // issuance does. Never hold either guard across provider verification.
        let Ok(_commit) = state.begin_config_commit().await else {
            return;
        };
        let lease = self.inbound.hold_authority();
        if lease.current_grants(&auth).is_err()
            || !self.eligible(&state.config.read(), alias, binding)
        {
            return;
        }
        let deadline = if let Some(expiry) = auth.principal.expires_at {
            let now = Instant::now();
            let Ok(wall_time) = SystemTime::now().duration_since(UNIX_EPOCH) else {
                return;
            };
            let remaining = Duration::from_secs(expiry).saturating_sub(wall_time);
            // Bound before adding: even a very large verified expiry cannot
            // overflow Instant or extend the sign-in's existing deadline.
            now + remaining.min(deadline.saturating_duration_since(now))
        } else {
            deadline
        };
        self.pending.hold_until(
            &token.access_token,
            PendingGrant::new(
                GrantBinding {
                    alias: alias.to_owned(),
                    issuer: binding.issuer.clone(),
                    client_id: binding.client_id.clone(),
                    principal: auth.principal.id,
                },
                client_auth,
                std::mem::take(&mut *refresh),
                provider_incarnation,
            ),
            deadline,
        );
    }

    pub(crate) async fn sweep_while_serving(
        &self,
        mut stopping: tokio::sync::watch::Receiver<bool>,
    ) {
        let interval = Duration::from_secs(60);
        let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = stopping.wait_for(|stopped| *stopped) => break,
                _ = ticks.tick() => {
                    self.pending.sweep_expired();
                    self.devices.sweep_expired();
                }
            }
        }
    }
}

/// Use the original flow deadline and a conservative bound from before the
/// token exchange, not from when verification finishes.
pub(crate) fn token_deadline(
    started: Instant,
    flow_deadline: Instant,
    expires_in: Option<u64>,
) -> Instant {
    started + pending_lifetime(expires_in, flow_deadline.saturating_duration_since(started))
}

/// A deadline that is live (claimable) or ambiguous (tombstoned).
enum Entry {
    /// The successful poll may be handed off until this instant.
    Live {
        deadline: Instant,
        provider_incarnation: String,
    },
    /// A duplicate sign-in made the code ambiguous; unclaimable until this
    /// instant, after which the entry is pruned.
    Ambiguous(Instant),
}

impl Entry {
    fn deadline(&self) -> Instant {
        match self {
            Self::Live { deadline, .. } | Self::Ambiguous(deadline) => *deadline,
        }
    }
}

/// Device authorization deadlines waiting for a successful poll.
///
/// The caller supplies a monotonic deadline it has already clamped to the
/// device code's remaining lifetime; this store never extends it.
#[derive(Default)]
pub struct DeviceDeadlines {
    held: Mutex<HashMap<[u8; 32], Entry>>,
}

impl DeviceDeadlines {
    /// Record the lifetime of a device code returned by device authorization.
    ///
    /// A deadline that has already passed is not recorded: there is nothing
    /// left to claim. A live entry for the same key is not extended; a repeat
    /// makes it ambiguous instead (see the module docs). At the bound, a new
    /// key is dropped, but a repeat of an existing key still tombstones.
    pub fn remember(
        &self,
        alias: &str,
        binding: &OidcBinding,
        device_code: &str,
        deadline: Instant,
        provider_incarnation: &str,
    ) {
        self.remember_at(
            alias,
            binding,
            device_code,
            deadline,
            provider_incarnation,
            Instant::now,
        );
    }

    /// Claim the deadline for `device_code` under `binding`, consuming a live
    /// entry.
    ///
    /// Returns `None` for an unknown, expired, or ambiguous entry, and for a
    /// code seen under a different alias, issuer, or client id. A tombstone is
    /// left in place so a later remember cannot revive it while it is live.
    #[cfg(test)]
    fn take(&self, alias: &str, binding: &OidcBinding, device_code: &str) -> Option<Instant> {
        self.take_at(alias, binding, device_code, None, Instant::now)
    }

    fn sweep_expired(&self) {
        let mut held = self.held.lock();
        let now = Instant::now();
        held.retain(|_, entry| entry.deadline() > now);
    }

    /// Read the live deadline before polling, without spending it on a retry.
    pub(crate) fn deadline(
        &self,
        alias: &str,
        binding: &OidcBinding,
        device_code: &str,
    ) -> Option<(Instant, String)> {
        let key = device_key(alias, binding, device_code);
        let held = self.held.lock();
        match held.get(&key) {
            Some(Entry::Live {
                deadline,
                provider_incarnation,
            }) if *deadline > Instant::now() => Some((*deadline, provider_incarnation.clone())),
            _ => None,
        }
    }

    /// Spend only the start observed before the poll. A code reissued while
    /// this request was at the IdP must not lend the old poll its lifetime.
    pub(crate) fn consume(
        &self,
        alias: &str,
        binding: &OidcBinding,
        device_code: &str,
        expected: Instant,
    ) -> Option<Instant> {
        self.take_at(alias, binding, device_code, Some(expected), Instant::now)
    }

    /// `clock` is invoked only after the store's mutex is held, so the instant a
    /// deadline is compared against cannot predate the lock acquisition.
    fn remember_at(
        &self,
        alias: &str,
        binding: &OidcBinding,
        device_code: &str,
        deadline: Instant,
        provider_incarnation: &str,
        clock: impl FnOnce() -> Instant,
    ) {
        let key = device_key(alias, binding, device_code);
        let mut held = self.held.lock();
        let now = clock();
        held.retain(|_, entry| entry.deadline() > now);
        if let Some(existing) = held.get(&key) {
            // A live entry cannot be extended or replaced: the duplicate is
            // ambiguous, and the tombstone lasts until the later deadline so
            // neither sign-in can be claimed.
            let until = existing.deadline().max(deadline);
            held.insert(key, Entry::Ambiguous(until));
            return;
        }
        if deadline <= now {
            return;
        }
        if held.len() >= MAX_PENDING_GRANTS {
            return;
        }
        held.insert(
            key,
            Entry::Live {
                deadline,
                provider_incarnation: provider_incarnation.to_owned(),
            },
        );
    }

    /// `clock` is invoked only after the store's mutex is held, so the instant a
    /// deadline is compared against cannot predate the lock acquisition.
    fn take_at(
        &self,
        alias: &str,
        binding: &OidcBinding,
        device_code: &str,
        expected: Option<Instant>,
        clock: impl FnOnce() -> Instant,
    ) -> Option<Instant> {
        let key = device_key(alias, binding, device_code);
        let mut held = self.held.lock();
        let now = clock();
        held.retain(|_, entry| entry.deadline() > now);
        match held.get(&key) {
            Some(Entry::Live { deadline, .. })
                if expected.is_none_or(|expected| expected == *deadline) =>
            {
                let deadline = *deadline;
                held.remove(&key);
                Some(deadline)
            }
            _ => None,
        }
    }
}

/// The key an entry is held under: a SHA-256 over the length-delimited alias,
/// issuer, effective client id, and device code. Length prefixes keep
/// adjacent fields from colliding; the code itself is never stored.
fn device_key(alias: &str, binding: &OidcBinding, device_code: &str) -> [u8; 32] {
    let mut digest = Sha256::new();
    for field in [
        alias,
        binding.issuer.as_str(),
        binding.client_id.as_str(),
        device_code,
    ] {
        digest.update((field.len() as u64).to_be_bytes());
        digest.update(field.as_bytes());
    }
    digest.finalize().into()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn binding(issuer: &str, client_id: &str) -> OidcBinding {
        OidcBinding {
            issuer: issuer.to_string(),
            client_id: client_id.to_string(),
        }
    }

    fn base() -> Instant {
        Instant::now()
    }

    #[tokio::test(start_paused = true)]
    async fn serving_sweep_prunes_idle_deadlines_and_stops_with_the_gateway() {
        let config = Config::default();
        let state = crate::api::tests::test_state(config.clone());
        let inbound = GatewayInboundAuth::from_config(&config, state.pairing).unwrap();
        let handoff = Arc::new(RefreshHandoff::new(Arc::new(inbound)));
        let now = Instant::now();
        let bound = binding("https://idp.example", "gateway");
        handoff
            .devices
            .remember_at("corp", &bound, "expired", now, "test-incarnation", || {
                now - Duration::from_secs(1)
            });
        handoff.devices.remember_at(
            "corp",
            &bound,
            "live",
            now + Duration::from_secs(30),
            "test-incarnation",
            || now - Duration::from_secs(1),
        );
        assert_eq!(handoff.devices.held.lock().len(), 2);
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let sweeping = Arc::clone(&handoff);
        let task =
            zeroclaw_spawn::spawn!(async move { sweeping.sweep_while_serving(stopping).await });
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        assert_eq!(handoff.devices.held.lock().len(), 1);
        assert!(handoff.devices.deadline("corp", &bound, "live").is_some());
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn exact_binding_is_required() {
        let deadlines = DeviceDeadlines::default();
        let deadline = base() + Duration::from_secs(30);
        let bound = binding("https://idp.example", "gateway");

        deadlines.remember("corp", &bound, "device-code", deadline, "test");

        assert_eq!(
            deadlines.take(
                "corp",
                &binding("https://other.example", "gateway"),
                "device-code"
            ),
            None
        );
        assert_eq!(
            deadlines.take(
                "corp",
                &binding("https://idp.example", "other-client"),
                "device-code"
            ),
            None
        );
        assert_eq!(
            deadlines.take(
                "other",
                &binding("https://idp.example", "gateway"),
                "device-code"
            ),
            None
        );
        assert_eq!(
            deadlines.take("corp", &bound, "device-code"),
            Some(deadline)
        );
    }

    #[test]
    fn a_deadline_is_consumed_once() {
        let deadlines = DeviceDeadlines::default();
        let deadline = base() + Duration::from_secs(30);
        let bound = binding("https://idp.example", "gateway");

        deadlines.remember("corp", &bound, "device-code", deadline, "test");

        assert_eq!(
            deadlines.take("corp", &bound, "device-code"),
            Some(deadline)
        );
        assert_eq!(deadlines.take("corp", &bound, "device-code"), None);
    }

    #[test]
    fn expired_and_missing_deadlines_fail_closed() {
        let deadlines = DeviceDeadlines::default();
        let bound = binding("https://idp.example", "gateway");

        assert_eq!(deadlines.take("corp", &bound, "never-seen"), None);

        // A deadline that is not strictly in the future is already expired.
        deadlines.remember("corp", &bound, "expired", base(), "test");
        assert_eq!(deadlines.take("corp", &bound, "expired"), None);

        let now = base();
        let deadline = now + Duration::from_secs(5);
        deadlines.remember_at(
            "corp",
            &bound,
            "ages-out",
            deadline,
            "test-incarnation",
            || now,
        );
        // At the deadline the entry is no longer live, so it cannot be claimed.
        assert_eq!(
            deadlines.take_at("corp", &bound, "ages-out", None, || deadline),
            None
        );
    }

    #[test]
    fn an_old_poll_cannot_spend_a_reissued_device_codes_deadline() {
        let deadlines = DeviceDeadlines::default();
        let now = base();
        let bound = binding("https://idp.example", "gateway");
        let first = now + Duration::from_secs(5);
        let replacement = first + Duration::from_secs(30);
        deadlines.remember_at(
            "corp",
            &bound,
            "device-code",
            first,
            "test-incarnation",
            || now,
        );
        deadlines.remember_at(
            "corp",
            &bound,
            "device-code",
            replacement,
            "test-incarnation",
            || first,
        );

        assert_eq!(
            deadlines.take_at("corp", &bound, "device-code", Some(first), || first),
            None
        );
        assert_eq!(
            deadlines.take_at("corp", &bound, "device-code", Some(replacement), || first),
            Some(replacement)
        );
    }

    #[test]
    fn duplicate_live_code_is_ambiguous_until_the_later_deadline() {
        let deadlines = DeviceDeadlines::default();
        let now = base();
        let bound = binding("https://idp.example", "gateway");
        let first = now + Duration::from_secs(60);
        let second = now + Duration::from_secs(30);

        deadlines.remember_at(
            "corp",
            &bound,
            "device-code",
            first,
            "test-incarnation",
            || now,
        );
        deadlines.remember_at(
            "corp",
            &bound,
            "device-code",
            second,
            "test-incarnation",
            || now,
        );

        // Ambiguous: neither deadline may be claimed.
        assert_eq!(
            deadlines.take_at("corp", &bound, "device-code", None, || now),
            None
        );

        // A further remember cannot revive it while the tombstone is live.
        let third = now + Duration::from_secs(10);
        deadlines.remember_at(
            "corp",
            &bound,
            "device-code",
            third,
            "test-incarnation",
            || now,
        );
        assert_eq!(
            deadlines.take_at("corp", &bound, "device-code", None, || now),
            None
        );

        // The tombstone runs until the later of the two deadlines.
        let before_later = first - Duration::from_secs(1);
        assert_eq!(
            deadlines.take_at("corp", &bound, "device-code", None, || before_later),
            None
        );

        // Once the tombstone has run out, a fresh poll may be recorded again.
        let later = first + Duration::from_secs(1);
        let fresh = later + Duration::from_secs(20);
        deadlines.remember_at(
            "corp",
            &bound,
            "device-code",
            fresh,
            "test-incarnation",
            || later,
        );
        assert_eq!(
            deadlines.take_at("corp", &bound, "device-code", None, || later),
            Some(fresh)
        );
    }

    #[test]
    fn capacity_is_hard_but_repeats_do_not_grow_the_map() {
        let deadlines = DeviceDeadlines::default();
        let now = base();
        let deadline = now + Duration::from_secs(30);
        let bound = binding("https://idp.example", "gateway");

        for i in 0..MAX_PENDING_GRANTS {
            deadlines.remember_at(
                "corp",
                &bound,
                &format!("code-{i}"),
                deadline,
                "test-incarnation",
                || now,
            );
        }

        // Past the bound a new key is not held.
        deadlines.remember_at(
            "corp",
            &bound,
            "one-too-many",
            deadline,
            "test-incarnation",
            || now,
        );
        assert_eq!(
            deadlines.take_at("corp", &bound, "one-too-many", None, || now),
            None
        );

        // An existing key still tombstones at the bound; the map does not grow.
        deadlines.remember_at(
            "corp",
            &bound,
            "code-0",
            deadline,
            "test-incarnation",
            || now,
        );
        assert_eq!(
            deadlines.take_at("corp", &bound, "code-0", None, || now),
            None
        );
        assert_eq!(deadlines.held.lock().len(), MAX_PENDING_GRANTS);
    }
}
