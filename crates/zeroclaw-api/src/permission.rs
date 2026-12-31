//! Reusable trusted-confirmation and action-fingerprint contract.
//!
//! This module freezes the cross-surface confirmation primitives consumed by
//! high-risk execution surfaces including shell and desktop computer-use:
//!
//! - [`ActionFingerprint`]: domain-separated SHA-256 digest over canonical
//!   action facts (never the display string or untrusted model-stated `intent`).
//! - [`TrustedConfirmation`]: serializable evidence of a decision issued by
//!   a trusted runtime approval manager or authenticated client backchannel.
//! - [`ConsumeOutcome`]: the deterministic single-use lifecycle terminal-state
//!   table (`Consumed`, `Replay`, `Expired`, `Superseded`, `ConflictingDeny`,
//!   `Cancelled`, `Stale`).
//! - [`TimeWindow`], [`ApproveOrDeny`], [`ApproverKind`], [`RouteId`]: typed
//!   provenance and freshness primitives with reserved extension points.
//!
//! Approval decisions never originate from model-supplied tool JSON. Callers
//! compute an [`ActionFingerprint`] via [`ActionFingerprintBuilder`] and obtain
//! [`TrustedConfirmation`] evidence from a trusted approval boundary.
//! The unkeyed fingerprint binds the action facts. Consumers must resolve the
//! issued confirmation through their trusted ledger to establish authenticity.
//! The runtime revalidates the action and freshness, mints its own single-use
//! permit, and atomically consumes that permit at the execution boundary.
//! The runtime permit cannot be cloned or serialized, and possessing a copy of
//! the confirmation evidence grants no authority to execute.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::principal::PrincipalId;

/// Domain-separated SHA-256 digest binding the exact security-relevant facts of
/// an action to a [`TrustedConfirmation`].
///
/// Construct via [`ActionFingerprintBuilder`] so every field is length-prefixed
/// and canonical; two actions with distinct field boundaries can never collide.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ActionFingerprint(#[serde(with = "hex_bytes32")] [u8; 32]);

impl ActionFingerprint {
    /// Construct from a precomputed 32-byte digest.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Raw 32-byte SHA-256 digest.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Lowercase hexadecimal representation (64 characters) for audit logs and
    /// wire diagnostics.
    #[must_use]
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }
}

impl std::fmt::Debug for ActionFingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ActionFingerprint")
            .field(&self.to_hex())
            .finish()
    }
}

impl std::fmt::Display for ActionFingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// Incremental builder for an injective, domain-separated [`ActionFingerprint`].
///
/// Every appended field is tagged with its field name and length-prefixed
/// (big-endian `u64`), preventing prefix/concatenation ambiguity across fields.
#[derive(Clone)]
pub struct ActionFingerprintBuilder {
    hasher: Sha256,
}

impl ActionFingerprintBuilder {
    /// Start a new fingerprint scoped to `domain` (e.g. `"zeroclaw.desktop.v1"`
    /// or `"zeroclaw.shell.v1"`).
    #[must_use]
    pub fn new(domain: &str) -> Self {
        let mut hasher = Sha256::new();
        write_len_prefixed(&mut hasher, b"zeroclaw.action-fingerprint.v1");
        write_len_prefixed(&mut hasher, domain.as_bytes());
        Self { hasher }
    }

    /// Append a named byte slice field.
    pub fn field_bytes(&mut self, name: &str, value: &[u8]) -> &mut Self {
        self.hasher.update([0x01]);
        write_len_prefixed(&mut self.hasher, name.as_bytes());
        write_len_prefixed(&mut self.hasher, value);
        self
    }

    /// Append a named UTF-8 string field.
    pub fn field_str(&mut self, name: &str, value: &str) -> &mut Self {
        self.field_bytes(name, value.as_bytes())
    }

    /// Append a named optional UTF-8 string field, distinguishing `None` from
    /// `Some("")`.
    pub fn field_opt_str(&mut self, name: &str, value: Option<&str>) -> &mut Self {
        match value {
            Some(v) => {
                self.hasher.update([0x02]);
                write_len_prefixed(&mut self.hasher, name.as_bytes());
                write_len_prefixed(&mut self.hasher, v.as_bytes());
            }
            None => {
                self.hasher.update([0x00]);
                write_len_prefixed(&mut self.hasher, name.as_bytes());
            }
        }
        self
    }

    /// Append a named unsigned 64-bit integer field.
    pub fn field_u64(&mut self, name: &str, value: u64) -> &mut Self {
        self.field_bytes(name, &value.to_be_bytes())
    }

    /// Append a named signed 64-bit integer field.
    pub fn field_i64(&mut self, name: &str, value: i64) -> &mut Self {
        self.field_bytes(name, &value.to_be_bytes())
    }

    /// Append a named boolean field.
    pub fn field_bool(&mut self, name: &str, value: bool) -> &mut Self {
        self.field_bytes(name, &[u8::from(value)])
    }

    /// Finalize into the 32-byte [`ActionFingerprint`].
    #[must_use]
    pub fn finish(self) -> ActionFingerprint {
        let digest: [u8; 32] = self.hasher.finalize().into();
        ActionFingerprint(digest)
    }
}

fn write_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

/// Binary outcome carried by a [`TrustedConfirmation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ApproveOrDeny {
    Approve,
    Deny,
}

/// Category of approver that produced a [`TrustedConfirmation`].
///
/// In v1, only [`ApproverKind::Human`] is an authorized approver for desktop
/// and shell confirmation. `Automated` is reserved for separately ratified
/// automated-approval support and must be rejected by consumers that require
/// human confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ApproverKind {
    Human,
    Automated,
}

/// Freshness window of a granted [`TrustedConfirmation`], in UTC epoch
/// milliseconds.
///
/// Constrains how long a granted confirmation remains valid for single-use
/// consumption before expiring as [`ConsumeOutcome::Expired`]. It is not a
/// wall-clock reply countdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct TimeWindow {
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
}

impl TimeWindow {
    /// Create a freshness window `[issued_at_ms, issued_at_ms + ttl_ms]`.
    #[must_use]
    pub const fn from_ttl_ms(issued_at_ms: u64, ttl_ms: u64) -> Self {
        Self {
            issued_at_ms,
            expires_at_ms: issued_at_ms.saturating_add(ttl_ms),
        }
    }

    /// Whether `now_ms` falls within `[issued_at_ms, expires_at_ms]`
    /// (inclusive of start, strictly before expiry, and failing closed when
    /// `expires_at_ms <= issued_at_ms` or the clock moved before `issued_at_ms`).
    #[must_use]
    pub const fn is_valid_at(self, now_ms: u64) -> bool {
        self.expires_at_ms > self.issued_at_ms
            && now_ms >= self.issued_at_ms
            && now_ms < self.expires_at_ms
    }
}

/// Identifier of the trusted approval route that delivered the confirmation
/// (e.g. `"cli"`, `"rpc.local"`, `"telegram.ops"`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct RouteId(pub String);

impl RouteId {
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Untrusted model-stated intent displayed side-by-side with the real action in
/// approval prompts.
///
/// Structural security invariant: `UntrustedIntent` is a display aid only and
/// must never be hashed into an [`ActionFingerprint`] or used as an
/// authorization input.
/// Deserialization applies the same display limits as [`Self::sanitize`] and
/// rejects an intent that is blank after sanitization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct UntrustedIntent(String);

impl UntrustedIntent {
    /// Maximum characters retained for display.
    pub const MAX_CHARS: usize = 200;

    /// Sanitize and clamp model-supplied intent text for display: strip
    /// control characters (replacing newlines/tabs with spaces) and clamp to
    /// [`Self::MAX_CHARS`]. Returns `None` if blank after sanitization.
    #[must_use]
    pub fn sanitize(raw: &str) -> Option<Self> {
        let cleaned: String = raw
            .chars()
            .map(|c| {
                if matches!(c, '\n' | '\r' | '\t') {
                    ' '
                } else {
                    c
                }
            })
            .filter(|c| !c.is_control())
            .collect();
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            return None;
        }
        let mut clamped: String = trimmed.chars().take(Self::MAX_CHARS).collect();
        clamped.truncate(clamped.trim_end().len());
        Some(Self(clamped))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for UntrustedIntent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::sanitize(&raw)
            .ok_or_else(|| serde::de::Error::custom("untrusted intent is blank after sanitization"))
    }
}

/// Structured confirmation produced by a trusted approval manager or
/// authenticated client backchannel.
///
/// Marked `#[non_exhaustive]` so reserved provenance fields
/// (`authentication_strength`, automated-approver `evidence`) can be added
/// without breaking consumers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TrustedConfirmation {
    /// Unique identifier for single-use consumption tracking in the confirmation
    /// ledger.
    pub confirmation_id: String,
    /// Exact action fingerprint this confirmation authorizes.
    pub action_fingerprint: ActionFingerprint,
    /// Approve or deny decision.
    pub decision: ApproveOrDeny,
    /// Freshness window after the decision was issued.
    pub validity_window: TimeWindow,
    /// Whether a human or automated reviewer produced the decision.
    pub approver_kind: ApproverKind,
    /// Trusted channel or surface that delivered the decision.
    pub trusted_route: RouteId,
    /// Canonical principal of the approver, when known.
    pub approver_identity: Option<PrincipalId>,
    /// Originating session key bound to the request so a confirmation from one
    /// session can never satisfy another.
    pub session_key: String,
}

impl TrustedConfirmation {
    /// Construct a new human-approved or human-denied confirmation.
    #[must_use]
    pub fn new(
        confirmation_id: impl Into<String>,
        action_fingerprint: ActionFingerprint,
        decision: ApproveOrDeny,
        validity_window: TimeWindow,
        approver_kind: ApproverKind,
        trusted_route: RouteId,
        approver_identity: Option<PrincipalId>,
        session_key: impl Into<String>,
    ) -> Self {
        Self {
            confirmation_id: confirmation_id.into(),
            action_fingerprint,
            decision,
            validity_window,
            approver_kind,
            trusted_route,
            approver_identity,
            session_key: session_key.into(),
        }
    }
}

/// Deterministic terminal state of attempting to consume a
/// [`TrustedConfirmation`] under the single-use lifecycle table.
///
/// Only [`ConsumeOutcome::Consumed`] authorizes execution; every other variant
/// fails closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ConsumeOutcome {
    /// Approved, first use, fingerprint and session matched, within freshness
    /// window: execute exactly once.
    Consumed,
    /// Second use of an already-consumed confirmation: rejected; must re-ask.
    Replay,
    /// Confirmation arrived or reached execution past `validity_window`:
    /// rejected; re-askable and not counted as an operator deny.
    Expired,
    /// Duplicate response to an already-settled request: ignored; no double
    /// execution.
    Superseded,
    /// Two responses disagreed (approve + deny) or decision was Deny:
    /// most-restrictive wins; fail-closed deny.
    ConflictingDeny,
    /// Request or turn was cancelled before consumption: abort; not a deny.
    Cancelled,
    /// Fingerprint, session, policy, target, or sidecar generation no longer
    /// matches at execution time: rejected; must re-ask.
    Stale,
}

impl ConsumeOutcome {
    /// Whether this outcome permits the fingerprinted action to execute.
    #[must_use]
    pub const fn allows_execution(self) -> bool {
        matches!(self, Self::Consumed)
    }

    /// Whether this outcome represents an operator/policy denial (as opposed to
    /// expiry, cancellation, or drift).
    #[must_use]
    pub const fn is_deny(self) -> bool {
        matches!(self, Self::ConflictingDeny)
    }
}

mod hex_bytes32 {
    use serde::{Deserializer, Serializer, de};

    pub fn serialize<S>(bytes: &[u8; 32], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&hex::encode(bytes))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<[u8; 32], D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw: String = serde::Deserialize::deserialize(deserializer)?;
        let decoded = hex::decode(&raw).map_err(de::Error::custom)?;
        decoded.try_into().map_err(|v: Vec<u8>| {
            de::Error::invalid_length(v.len(), &"32-byte (64 hex char) action fingerprint")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_is_deterministic_and_domain_separated() {
        let mut a = ActionFingerprintBuilder::new("zeroclaw.desktop.v1");
        a.field_str("app", "com.apple.TextEdit")
            .field_u64("window_id", 42);
        let fp_a = a.finish();

        let mut a_again = ActionFingerprintBuilder::new("zeroclaw.desktop.v1");
        a_again
            .field_str("app", "com.apple.TextEdit")
            .field_u64("window_id", 42);
        assert_eq!(fp_a, a_again.finish());

        let mut different_domain = ActionFingerprintBuilder::new("zeroclaw.shell.v1");
        different_domain
            .field_str("app", "com.apple.TextEdit")
            .field_u64("window_id", 42);
        assert_ne!(fp_a, different_domain.finish());
    }

    #[test]
    fn fingerprint_is_injective_across_field_boundaries_and_options() {
        // Length-prefixing prevents ("ab", "c") colliding with ("a", "bc").
        let mut left = ActionFingerprintBuilder::new("zeroclaw.desktop.v1");
        left.field_str("x", "ab").field_str("y", "c");

        let mut right = ActionFingerprintBuilder::new("zeroclaw.desktop.v1");
        right.field_str("x", "a").field_str("y", "bc");
        assert_ne!(left.finish(), right.finish());

        // None vs Some("") must remain distinct.
        let mut opt_none = ActionFingerprintBuilder::new("zeroclaw.desktop.v1");
        opt_none.field_opt_str("title", None);

        let mut opt_empty = ActionFingerprintBuilder::new("zeroclaw.desktop.v1");
        opt_empty.field_opt_str("title", Some(""));
        assert_ne!(opt_none.finish(), opt_empty.finish());
    }

    #[test]
    fn fingerprint_round_trips_through_json_as_64_hex_chars() {
        let mut builder = ActionFingerprintBuilder::new("zeroclaw.desktop.v1");
        builder.field_str("action", "click");
        let fp = builder.finish();

        let json = serde_json::to_string(&fp).expect("serialize fingerprint");
        assert_eq!(json.len(), 66); // 64 hex chars + 2 quotes
        let decoded: ActionFingerprint =
            serde_json::from_str(&json).expect("deserialize fingerprint");
        assert_eq!(decoded, fp);

        assert!(serde_json::from_str::<ActionFingerprint>("\"deadbeef\"").is_err());
    }

    #[test]
    fn time_window_validates_bounds_and_fails_closed_on_degenerate_windows() {
        let win = TimeWindow::from_ttl_ms(1_000, 30_000);
        assert!(!win.is_valid_at(999));
        assert!(win.is_valid_at(1_000));
        assert!(win.is_valid_at(30_999));
        assert!(!win.is_valid_at(31_000));

        let zero_ttl = TimeWindow::from_ttl_ms(1_000, 0);
        assert!(!zero_ttl.is_valid_at(1_000));

        let inverted = TimeWindow {
            issued_at_ms: 2_000,
            expires_at_ms: 1_000,
        };
        assert!(!inverted.is_valid_at(1_500));
    }

    #[test]
    fn untrusted_intent_strips_controls_and_clamps_length() {
        assert_eq!(
            UntrustedIntent::sanitize("   \n\t\x1b[31m  "),
            Some(UntrustedIntent("[31m".to_string()))
        );
        assert_eq!(UntrustedIntent::sanitize("   \n\t  "), None);

        let long = "a".repeat(UntrustedIntent::MAX_CHARS + 50);
        let sanitized = UntrustedIntent::sanitize(&long).expect("non-empty");
        assert_eq!(
            sanitized.as_str().chars().count(),
            UntrustedIntent::MAX_CHARS
        );
    }

    #[test]
    fn untrusted_intent_deserialization_applies_display_limits() {
        let raw = "  \n\tOpen\x1b\tfile  ";
        let wire = serde_json::to_string(raw).expect("serialize raw intent");
        let parsed: UntrustedIntent = serde_json::from_str(&wire).expect("deserialize intent");
        assert_eq!(parsed.as_str(), "Open file");
        assert_eq!(
            serde_json::to_string(&parsed).expect("serialize intent"),
            "\"Open file\""
        );

        let raw = "界".repeat(UntrustedIntent::MAX_CHARS + 1);
        let wire = serde_json::to_string(&raw).expect("serialize long intent");
        let parsed: UntrustedIntent = serde_json::from_str(&wire).expect("deserialize long intent");
        assert_eq!(parsed.as_str(), "界".repeat(UntrustedIntent::MAX_CHARS));
    }

    #[test]
    fn untrusted_intent_deserialization_rejects_blank_values() {
        for raw in ["", "  \n\t\x1b  "] {
            let wire = serde_json::to_string(raw).expect("serialize blank intent");
            assert!(serde_json::from_str::<UntrustedIntent>(&wire).is_err());
        }
    }

    #[test]
    fn untrusted_intent_clamped_at_whitespace_roundtrips() {
        let raw = format!("{} suffix", "界".repeat(UntrustedIntent::MAX_CHARS - 1));
        let intent = UntrustedIntent::sanitize(&raw).expect("non-empty intent");
        assert_eq!(intent.as_str(), "界".repeat(UntrustedIntent::MAX_CHARS - 1));
        let wire = serde_json::to_string(&intent).expect("serialize intent");
        let parsed: UntrustedIntent = serde_json::from_str(&wire).expect("deserialize intent");
        assert_eq!(parsed, intent);
    }

    #[test]
    fn only_consumed_outcome_allows_execution() {
        for outcome in [
            ConsumeOutcome::Replay,
            ConsumeOutcome::Expired,
            ConsumeOutcome::Superseded,
            ConsumeOutcome::ConflictingDeny,
            ConsumeOutcome::Cancelled,
            ConsumeOutcome::Stale,
        ] {
            assert!(!outcome.allows_execution(), "{outcome:?} must fail closed");
        }
        assert!(ConsumeOutcome::Consumed.allows_execution());
        assert!(ConsumeOutcome::ConflictingDeny.is_deny());
        assert!(!ConsumeOutcome::Expired.is_deny());
        assert!(!ConsumeOutcome::Cancelled.is_deny());
    }

    #[test]
    fn trusted_confirmation_round_trips_json() {
        let mut b = ActionFingerprintBuilder::new("zeroclaw.desktop.v1");
        b.field_str("action", "ax_press");
        let confirmation = TrustedConfirmation::new(
            "conf-1",
            b.finish(),
            ApproveOrDeny::Approve,
            TimeWindow::from_ttl_ms(10_000, 30_000),
            ApproverKind::Human,
            RouteId::new("cli"),
            Some(PrincipalId::shared_operator()),
            "session-abc",
        );

        let raw = serde_json::to_string(&confirmation).expect("serialize");
        let parsed: TrustedConfirmation = serde_json::from_str(&raw).expect("deserialize");
        assert_eq!(parsed, confirmation);
    }
}
