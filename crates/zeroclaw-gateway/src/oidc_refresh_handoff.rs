//! Device-code deadline metadata for the OIDC refresh-grant handoff.
//!
//! A device sign-in produces a device code that the gateway polls for. When a
//! poll succeeds, the certificate request that follows has to know how long
//! that particular sign-in may still be claimed. This module records only that
//! deadline: the monotonic instant by which a successful poll must be handed
//! off.
//!
//! Nothing here holds a device code. An entry is keyed by a SHA-256 over the
//! length-delimited alias, issuer, effective client id, and device code, so a
//! leaked or dumped map reveals no credential.
//!
//! The store is bounded by [`MAX_PENDING_GRANTS`], the same ceiling the
//! runtime applies to pending refresh grants: a flood of sign-ins cannot grow
//! memory without limit, and past the bound a new deadline is simply not held.
//! Expired entries are pruned on every path.
//!
//! A device code is expected to be polled successfully once. If the same code
//! under the same binding is remembered again while its entry is still live,
//! the two deadlines disagree and neither may be chosen: the entry becomes an
//! ambiguous tombstone lasting until the later of the two deadlines. A
//! tombstone is never claimed, and a further remember cannot revive it while
//! it is live. This fails closed instead of guessing.

use std::collections::HashMap;
use std::time::Instant;

use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use zeroclaw_runtime::rpc::auth::OidcBinding;
use zeroclaw_runtime::security::auth_provider::MAX_PENDING_GRANTS;

/// A deadline that is live (claimable) or ambiguous (tombstoned).
enum Entry {
    /// The successful poll may be handed off until this instant.
    Live(Instant),
    /// A duplicate sign-in made the code ambiguous; unclaimable until this
    /// instant, after which the entry is pruned.
    Ambiguous(Instant),
}

impl Entry {
    fn deadline(&self) -> Instant {
        match self {
            Self::Live(deadline) | Self::Ambiguous(deadline) => *deadline,
        }
    }
}

/// Deadline metadata for successful device-code polls awaiting handoff.
///
/// The caller supplies a monotonic deadline it has already clamped to the
/// device code's remaining lifetime; this store never extends it.
#[derive(Default)]
pub struct DeviceDeadlines {
    held: Mutex<HashMap<[u8; 32], Entry>>,
}

impl DeviceDeadlines {
    /// Record that the successful poll of `device_code` under `binding` may be
    /// handed off until `deadline`.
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
    ) {
        self.remember_at(alias, binding, device_code, deadline, Instant::now);
    }

    /// Claim the deadline for `device_code` under `binding`, consuming a live
    /// entry.
    ///
    /// Returns `None` for an unknown, expired, or ambiguous entry, and for a
    /// code seen under a different alias, issuer, or client id. A tombstone is
    /// left in place so a later remember cannot revive it while it is live.
    pub fn take(&self, alias: &str, binding: &OidcBinding, device_code: &str) -> Option<Instant> {
        self.take_at(alias, binding, device_code, Instant::now)
    }

    /// `clock` is invoked only after the store's mutex is held, so the instant a
    /// deadline is compared against cannot predate the lock acquisition.
    fn remember_at(
        &self,
        alias: &str,
        binding: &OidcBinding,
        device_code: &str,
        deadline: Instant,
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
        held.insert(key, Entry::Live(deadline));
    }

    /// `clock` is invoked only after the store's mutex is held, so the instant a
    /// deadline is compared against cannot predate the lock acquisition.
    fn take_at(
        &self,
        alias: &str,
        binding: &OidcBinding,
        device_code: &str,
        clock: impl FnOnce() -> Instant,
    ) -> Option<Instant> {
        let key = device_key(alias, binding, device_code);
        let mut held = self.held.lock();
        let now = clock();
        held.retain(|_, entry| entry.deadline() > now);
        match held.get(&key) {
            Some(Entry::Live(deadline)) => {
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

    #[test]
    fn exact_binding_is_required() {
        let deadlines = DeviceDeadlines::default();
        let deadline = base() + Duration::from_secs(30);
        let bound = binding("https://idp.example", "gateway");

        deadlines.remember("corp", &bound, "device-code", deadline);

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

        deadlines.remember("corp", &bound, "device-code", deadline);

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
        deadlines.remember("corp", &bound, "expired", base());
        assert_eq!(deadlines.take("corp", &bound, "expired"), None);

        let now = base();
        let deadline = now + Duration::from_secs(5);
        deadlines.remember_at("corp", &bound, "ages-out", deadline, || now);
        // At the deadline the entry is no longer live, so it cannot be claimed.
        assert_eq!(
            deadlines.take_at("corp", &bound, "ages-out", || deadline),
            None
        );
    }

    #[test]
    fn duplicate_live_code_is_ambiguous_until_the_later_deadline() {
        let deadlines = DeviceDeadlines::default();
        let now = base();
        let bound = binding("https://idp.example", "gateway");
        let first = now + Duration::from_secs(60);
        let second = now + Duration::from_secs(30);

        deadlines.remember_at("corp", &bound, "device-code", first, || now);
        deadlines.remember_at("corp", &bound, "device-code", second, || now);

        // Ambiguous: neither deadline may be claimed.
        assert_eq!(
            deadlines.take_at("corp", &bound, "device-code", || now),
            None
        );

        // A further remember cannot revive it while the tombstone is live.
        let third = now + Duration::from_secs(10);
        deadlines.remember_at("corp", &bound, "device-code", third, || now);
        assert_eq!(
            deadlines.take_at("corp", &bound, "device-code", || now),
            None
        );

        // The tombstone runs until the later of the two deadlines.
        let before_later = first - Duration::from_secs(1);
        assert_eq!(
            deadlines.take_at("corp", &bound, "device-code", || before_later),
            None
        );

        // Once the tombstone has run out, a fresh poll may be recorded again.
        let later = first + Duration::from_secs(1);
        let fresh = later + Duration::from_secs(20);
        deadlines.remember_at("corp", &bound, "device-code", fresh, || later);
        assert_eq!(
            deadlines.take_at("corp", &bound, "device-code", || later),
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
            deadlines.remember_at("corp", &bound, &format!("code-{i}"), deadline, || now);
        }

        // Past the bound a new key is not held.
        deadlines.remember_at("corp", &bound, "one-too-many", deadline, || now);
        assert_eq!(
            deadlines.take_at("corp", &bound, "one-too-many", || now),
            None
        );

        // An existing key still tombstones at the bound; the map does not grow.
        deadlines.remember_at("corp", &bound, "code-0", deadline, || now);
        assert_eq!(deadlines.take_at("corp", &bound, "code-0", || now), None);
        assert_eq!(deadlines.held.lock().len(), MAX_PENDING_GRANTS);
    }
}
