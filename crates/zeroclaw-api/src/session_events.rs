//! Append-only session event contract.
//!
//! The event stream is the canonical history.  Message lists, turn status and
//! timelines are projections and must not become a second writer.  This module
//! deliberately contains no storage or runtime dependencies: SQLite and JSONL
//! implementations live in `zeroclaw-infra` and the admission/coordinator
//! lives in `zeroclaw-kernel`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
pub mod capture;
pub mod catalog;
pub mod codec;
pub mod context_read;
mod index;
pub mod lineage;
pub mod management;
pub mod payloads;
pub mod projection;
mod provider_observation;
pub mod rules;
pub mod search;
pub mod transcript;
pub mod views;
pub use codec::*;
pub use provider_observation::order_provider_segments;
use sha2::{Digest as ShaDigest, Sha256};
use std::fmt;
use uuid::Uuid;

macro_rules! opaque_id {
    ($name:ident) => {
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                validate_id(&self.0).map_err(serde::ser::Error::custom)?;
                self.0.serialize(serializer)
            }
        }

        impl $name {
            #[must_use]
            pub fn new() -> Self {
                Self(Uuid::new_v4().to_string())
            }

            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub fn parse(value: impl Into<String>) -> Result<Self, ContractError> {
                let value = value.into();
                validate_id(&value)?;
                Ok(Self(value))
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = String::deserialize(deserializer)?;
                Self::parse(value).map_err(serde::de::Error::custom)
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }
    };
}

opaque_id!(SessionId);

/// One root or derived agent stream, independently ordered within a logical
/// session. This retains the published UUID wire identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(transparent)]
pub struct SessionStreamId(pub Uuid);

impl SessionStreamId {
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    pub fn parse(value: impl AsRef<str>) -> Result<Self, ContractError> {
        Uuid::parse_str(value.as_ref())
            .map(Self)
            .map_err(|error| ContractError::InvalidRequest(error.to_string()))
    }

    /// Resolve the root stream of a logical session without a second mutable
    /// identity registry. UUID session IDs keep their value; other opaque
    /// session IDs use a domain-separated UUID derived from the canonical ID.
    pub fn for_session(session: &SessionId) -> Result<Self, ContractError> {
        validate_id(session.as_str())?;
        Ok(Self::from(session.as_str()))
    }

    /// Internal construction from a canonical session ID or generated child
    /// key. Wire deserialization accepts UUID values only.
    pub fn from_key(value: impl Into<String>) -> Result<Self, ContractError> {
        Self::for_session(&SessionId::parse(value)?)
    }
}

impl Default for SessionStreamId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for SessionStreamId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl From<&str> for SessionStreamId {
    fn from(value: &str) -> Self {
        if let Ok(uuid) = Uuid::parse_str(value) {
            return Self(uuid);
        }
        let digest = Sha256::digest(format!("zeroclaw/root-stream/v1\0{value}"));
        let mut bytes = [0u8; 16];
        bytes.copy_from_slice(&digest[..16]);
        bytes[6] = (bytes[6] & 0x0f) | 0x80;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        Self(Uuid::from_bytes(bytes))
    }
}

impl From<String> for SessionStreamId {
    fn from(value: String) -> Self {
        Self::from(value.as_str())
    }
}

opaque_id!(BranchId);
opaque_id!(TurnId);
opaque_id!(InvocationId);
opaque_id!(EventId);
opaque_id!(MessageId);
opaque_id!(PayloadId);

/// Maximum native append-batch byte budget. Reads have no byte budget.
pub const MAX_BATCH_BYTES: usize = 64 * 1024 * 1024;

/// A stream-local durable cursor. Sequence zero denotes the empty prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct EventCursor {
    pub stream_id: SessionStreamId,
    pub sequence: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CursorError {
    #[error("expected session stream {expected}, received {received}")]
    WrongStream {
        expected: SessionStreamId,
        received: SessionStreamId,
    },
    #[error("event sequence {received} does not follow {previous}")]
    Discontinuous { previous: u64, received: u64 },
}

impl EventCursor {
    #[must_use]
    pub fn beginning(stream_id: SessionStreamId) -> Self {
        Self {
            stream_id,
            sequence: 0,
        }
    }

    /// Accept exactly the next committed event in this stream. A rejected
    /// position leaves the last consumed prefix unchanged.
    pub fn advance(&mut self, next: Self) -> Result<(), CursorError> {
        if self.stream_id != next.stream_id {
            return Err(CursorError::WrongStream {
                expected: self.stream_id,
                received: next.stream_id,
            });
        }
        if self.sequence.checked_add(1) != Some(next.sequence) {
            return Err(CursorError::Discontinuous {
                previous: self.sequence,
                received: next.sequence,
            });
        }
        *self = next;
        Ok(())
    }
}

/// Hex encoded SHA-256 value used for request commitments and migration identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Digest(String);

impl Digest {
    #[must_use]
    pub fn zero() -> Self {
        Self("0".repeat(64))
    }

    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self(hex_encode(&Sha256::digest(bytes)))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for Digest {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl Default for Digest {
    fn default() -> Self {
        Self::zero()
    }
}

/// Timestamp represented as Unix milliseconds to keep the API independent of
/// a date/time implementation.
pub type Timestamp = i64;

/// Non-secret, historical attribution for one authenticated operation.
/// Credential lifetime and effective grants remain live entrance authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthenticationObservation {
    pub actor_kind: crate::principal::ActorKind,
    pub auth_method: crate::principal::AuthMethod,
    pub auth_provider_alias: Option<String>,
    pub trust_domain: String,
    pub mfa_verified: bool,
}

impl From<&crate::principal::Principal> for AuthenticationObservation {
    fn from(principal: &crate::principal::Principal) -> Self {
        Self {
            actor_kind: principal.actor,
            auth_method: principal.auth_method,
            auth_provider_alias: principal.provider_alias.clone(),
            trust_domain: principal.trust_domain.clone(),
            mfa_verified: principal.mfa_verified,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum EventActor {
    Principal {
        principal_id: String,
    },
    /// Authenticated platform subject, without an inferred canonical principal
    /// or any authority granted by this historical attribution.
    ChannelResponder {
        channel: String,
        responder_id: String,
    },
    System {
        component: String,
    },
}

impl Default for EventActor {
    fn default() -> Self {
        Self::System {
            component: "unknown".to_owned(),
        }
    }
}

impl EventKind {
    #[must_use]
    pub fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }

    #[must_use]
    pub fn requires_invocation(&self) -> bool {
        matches!(
            self,
            Self::ProviderRequestPrepared
                | Self::ProviderAttemptStarted
                | Self::ProviderResponseProgressObserved
                | Self::ProviderAttemptCompleted
                | Self::ProviderAttemptFailed
                | Self::ToolCallProposed
                | Self::ApprovalConsumed
                | Self::ToolEffectStarted
                | Self::ToolEffectProgressObserved
                | Self::ToolEffectCompleted
                | Self::ToolEffectFailed
                | Self::InvocationOutcomeUnknown
                | Self::InvocationCancelled
                | Self::DeliveryStarted
                | Self::DeliveryCompleted
                | Self::DeliveryFailed
                | Self::ChildInvocationRequested
                | Self::ChildInvocationCompleted
                | Self::ChildInvocationRejected
                | Self::ChildCancellationRequested
                | Self::ChildResultConsumed
        )
    }
}

/// Versioned, object-shaped event payload.  Concrete coordinators construct
/// these objects from their typed command/event variants; the store never
/// accepts arbitrary event tags or mutates fields.
#[derive(Clone, Debug, PartialEq)]
pub struct EventBody {
    pub codec_version: u32,
    pub data: EventData,
}
impl Serialize for EventBody {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let EventData::Unknown { raw_body, .. } = &self.data {
            return raw_body.serialize(serializer);
        }
        #[derive(Serialize)]
        struct Wire<'a> {
            codec_version: u32,
            #[serde(flatten)]
            data: &'a EventData,
        }
        Wire {
            codec_version: self.codec_version,
            data: &self.data,
        }
        .serialize(serializer)
    }
}
impl<'de> Deserialize<'de> for EventBody {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let version = value
            .get("codec_version")
            .and_then(Value::as_u64)
            .and_then(|version| u32::try_from(version).ok())
            .ok_or_else(|| serde::de::Error::custom("invalid body codec version"))?;
        let kind: EventKind = serde_json::from_value(
            value
                .get("kind")
                .cloned()
                .ok_or_else(|| serde::de::Error::custom("missing event kind"))?,
        )
        .map_err(serde::de::Error::custom)?;
        // Serde's adjacent-tagged `other` unit variant rejects a future tag
        // carrying an object in `fields`. Inspect the tag first so future
        // bodies are skipped without weakening validation of known bodies.
        let data = if version == 1 && !kind.is_unknown() {
            serde_json::from_value(value).map_err(serde::de::Error::custom)?
        } else {
            EventData::Unknown { raw_body: value }
        };
        Ok(Self {
            codec_version: version,
            data,
        })
    }
}
impl EventBody {
    pub fn kind(&self) -> EventKind {
        self.data.kind()
    }
    /// Exact event type, including types this binary cannot interpret.
    pub fn raw_kind(&self) -> String {
        match &self.data {
            EventData::Unknown { raw_body } => raw_body
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned(),
            _ => serde_json::to_value(self.kind())
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_else(|| "unknown".to_owned()),
        }
    }
    pub fn fields(&self) -> Value {
        if let EventData::Unknown { raw_body, .. } = &self.data {
            return raw_body.get("fields").cloned().unwrap_or(Value::Null);
        }
        serde_json::to_value(&self.data)
            .ok()
            .and_then(|value| value.get("fields").cloned())
            .unwrap_or(Value::Null)
    }
    pub fn validate(&self) -> Result<(), ContractError> {
        if self.codec_version != 1 {
            return Err(ContractError::InvalidBody(
                "unsupported body codec version".to_owned(),
            ));
        }
        if self.kind().is_unknown() {
            return Err(ContractError::InvalidBody(
                "unknown event kinds cannot be written".to_owned(),
            ));
        }
        for reference in self.data.stored_refs()? {
            validate_id(reference.payload_id.as_str())?;
            if reference.expected_codec.is_empty() {
                return Err(ContractError::InvalidPayload(
                    "invalid stored payload reference".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

/// Canonical event envelope. `sequence` and `committed_at` are assigned by the
/// backend and must be zero/empty on an append request.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionEvent {
    pub schema_version: u32,
    pub event_id: EventId,
    pub stream_id: SessionStreamId,
    pub sequence: u64,
    pub branch_id: Option<BranchId>,
    pub turn_id: Option<TurnId>,
    pub causation_id: Option<EventId>,
    pub invocation_id: Option<InvocationId>,
    pub occurred_at: Timestamp,
    pub committed_at: Timestamp,
    pub actor: EventActor,
    pub body: EventBody,
}

// EventData owns the type. The wire envelope exposes it without persisting a
// second independently mutable field beside the semantic body.
impl Serialize for SessionEvent {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut body = serde_json::to_value(&self.body).map_err(serde::ser::Error::custom)?;
        let kind = body
            .as_object_mut()
            .and_then(|body| body.remove("kind"))
            .ok_or_else(|| serde::ser::Error::custom("event body kind missing"))?;
        #[derive(Serialize)]
        struct Wire<'a> {
            schema_version: u32,
            event_id: &'a EventId,
            stream_id: &'a SessionStreamId,
            sequence: u64,
            branch_id: &'a Option<BranchId>,
            turn_id: &'a Option<TurnId>,
            causation_id: &'a Option<EventId>,
            invocation_id: &'a Option<InvocationId>,
            occurred_at: Timestamp,
            committed_at: Timestamp,
            actor: &'a EventActor,
            kind: Value,
            body: Value,
        }
        Wire {
            schema_version: self.schema_version,
            event_id: &self.event_id,
            stream_id: &self.stream_id,
            sequence: self.sequence,
            branch_id: &self.branch_id,
            turn_id: &self.turn_id,
            causation_id: &self.causation_id,
            invocation_id: &self.invocation_id,
            occurred_at: self.occurred_at,
            committed_at: self.committed_at,
            actor: &self.actor,
            kind,
            body,
        }
        .serialize(serializer)
    }
}
impl<'de> Deserialize<'de> for SessionEvent {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            schema_version: u32,
            event_id: EventId,
            stream_id: SessionStreamId,
            sequence: u64,
            branch_id: Option<BranchId>,
            turn_id: Option<TurnId>,
            causation_id: Option<EventId>,
            invocation_id: Option<InvocationId>,
            occurred_at: Timestamp,
            committed_at: Timestamp,
            actor: EventActor,
            kind: String,
            body: Value,
        }
        let mut wire = Wire::deserialize(deserializer)?;
        let body = wire
            .body
            .as_object_mut()
            .ok_or_else(|| serde::de::Error::custom("event body is not an object"))?;
        if body.contains_key("kind") {
            return Err(serde::de::Error::custom(
                "event type must occur only in the envelope",
            ));
        }
        body.insert("kind".into(), Value::String(wire.kind));
        Ok(Self {
            schema_version: wire.schema_version,
            event_id: wire.event_id,
            stream_id: wire.stream_id,
            sequence: wire.sequence,
            branch_id: wire.branch_id,
            turn_id: wire.turn_id,
            causation_id: wire.causation_id,
            invocation_id: wire.invocation_id,
            occurred_at: wire.occurred_at,
            committed_at: wire.committed_at,
            actor: wire.actor,
            body: serde_json::from_value(wire.body).map_err(serde::de::Error::custom)?,
        })
    }
}

impl SessionEvent {
    /// Static envelope checks for committed reads. Unknown body codecs/tags
    /// retain their position and original bytes without guessing semantics.
    pub fn validate_recorded(&self) -> Result<(), ContractError> {
        if self.schema_version != 1 {
            return Err(ContractError::UnsupportedSchema(self.schema_version));
        }
        if self.sequence == 0 || self.committed_at <= 0 || self.occurred_at < 0 {
            return Err(ContractError::InvalidEnvelope(
                "invalid committed envelope".into(),
            ));
        }
        if !self.body.kind().is_unknown() {
            self.body.validate()?;
            if self.body.kind().requires_invocation() && self.invocation_id.is_none() {
                return Err(ContractError::InvalidEnvelope(
                    "committed invocation missing identity".into(),
                ));
            }
        }
        Ok(())
    }
    pub fn typed(
        stream_id: SessionStreamId,
        data: EventData,
        actor: EventActor,
    ) -> Result<Self, ContractError> {
        let event = Self {
            schema_version: 1,
            event_id: EventId::new(),
            stream_id,
            sequence: 0,
            branch_id: None,
            turn_id: None,
            causation_id: None,
            invocation_id: None,
            occurred_at: now_millis(),
            committed_at: 0,
            actor,
            body: EventBody {
                codec_version: 1,
                data,
            },
        };
        event.body.validate()?;
        Ok(event)
    }

    pub fn new(
        stream_id: SessionStreamId,
        kind: EventKind,
        fields: Value,
        actor: EventActor,
    ) -> Result<Self, ContractError> {
        let event = Self {
            schema_version: 1,
            event_id: EventId::new(),
            stream_id,
            sequence: 0,
            branch_id: None,
            turn_id: None,
            causation_id: None,
            invocation_id: None,
            occurred_at: now_millis(),
            committed_at: 0,
            actor,
            body: EventBody {
                codec_version: 1,
                data: serde_json::from_value(serde_json::json!({"kind": kind, "fields": fields}))
                    .map_err(|error| ContractError::InvalidBody(error.to_string()))?,
            },
        };
        // Callers may fill envelope-owned references such as invocation_id,
        // turn_id, and branch_id immediately after construction. Full
        // admission validation runs when the batch is appended.
        event.body.validate()?;
        Ok(event)
    }

    pub fn validate_for_append(&self) -> Result<(), ContractError> {
        if self.schema_version != 1 {
            return Err(ContractError::UnsupportedSchema(self.schema_version));
        }
        if self.sequence != 0 || self.committed_at != 0 {
            return Err(ContractError::InvalidEnvelope(
                "backend-owned sequence or commit time was supplied".to_owned(),
            ));
        }
        validate_id(self.event_id.as_str())?;
        if let EventData::SessionStarted { session_id, .. } = &self.body.data {
            validate_id(session_id.as_str())?;
        }
        for id in [
            self.branch_id.as_ref().map(BranchId::as_str),
            self.turn_id.as_ref().map(TurnId::as_str),
            self.invocation_id.as_ref().map(InvocationId::as_str),
            self.causation_id.as_ref().map(EventId::as_str),
        ]
        .into_iter()
        .flatten()
        {
            validate_id(id)?;
        }
        if self.occurred_at < 0 {
            return Err(ContractError::InvalidEnvelope(
                "negative observation timestamp".into(),
            ));
        }
        let actor = match &self.actor {
            EventActor::Principal { principal_id } => principal_id,
            EventActor::ChannelResponder {
                channel,
                responder_id,
            } => {
                if channel.trim().is_empty() || channel.len() > 2048 {
                    return Err(ContractError::InvalidEnvelope(
                        "invalid channel attribution".into(),
                    ));
                }
                responder_id
            }
            EventActor::System { component } => component,
        };
        if actor.trim().is_empty() || actor.len() > 2048 {
            return Err(ContractError::InvalidEnvelope(
                "invalid actor attribution".into(),
            ));
        }
        if self.event_id.as_str().is_empty() {
            return Err(ContractError::InvalidEnvelope(
                "event_id is required".to_owned(),
            ));
        }
        if self.body.kind().requires_invocation() && self.invocation_id.is_none() {
            return Err(ContractError::InvalidEnvelope(format!(
                "event kind {:?} requires invocation_id",
                self.body.kind()
            )));
        }
        self.body.validate()
    }

    /// Canonical bytes used for request commitments and export.  The
    /// serde struct field order is fixed by this source type and is covered by
    /// backend conformance fixtures.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, ContractError> {
        canonical_json(self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayloadRecord {
    pub payload_id: PayloadId,
    pub codec: String,
    pub body: Vec<u8>,
}

impl PayloadRecord {
    pub fn json(codec: &str, value: &impl Serialize) -> Result<Self, ContractError> {
        Self::new(PayloadId::new(), codec.to_owned(), canonical_json(value)?)
    }
    pub fn new(payload_id: PayloadId, codec: String, body: Vec<u8>) -> Result<Self, ContractError> {
        if codec.trim().is_empty() {
            return Err(ContractError::InvalidPayload("codec is empty".to_owned()));
        }
        Ok(Self {
            payload_id,
            codec,
            body,
        })
    }

    pub fn validate(&self) -> Result<(), ContractError> {
        validate_id(self.payload_id.as_str())?;
        if self.codec.trim().is_empty() {
            return Err(ContractError::InvalidPayload("codec is empty".to_owned()));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppendRequest {
    pub stream_id: SessionStreamId,
    pub expected_head: EventCursor,
    pub idempotency_key: String,
    pub events: Vec<SessionEvent>,
    #[serde(default)]
    pub payloads: Vec<PayloadRecord>,
    #[serde(default)]
    pub erasure_reference_commitment: Option<Digest>,
}

impl AppendRequest {
    pub fn validate(&self) -> Result<(), ContractError> {
        self.validate_events(&self.events)
    }

    fn validate_events(&self, events: &[SessionEvent]) -> Result<(), ContractError> {
        if events.len() > 10_000 || self.payloads.len() > 10_000 {
            return Err(ContractError::InvalidRequest(
                "batch item limit exceeded".to_owned(),
            ));
        }
        let mut bytes = 0usize;
        for event in events {
            bytes = bytes
                .checked_add(event.canonical_bytes()?.len())
                .ok_or_else(|| ContractError::InvalidRequest("batch size overflow".to_owned()))?;
        }
        for payload in &self.payloads {
            bytes = bytes
                .checked_add(payload.body.len())
                .ok_or_else(|| ContractError::InvalidRequest("batch size overflow".to_owned()))?;
        }
        if bytes > MAX_BATCH_BYTES {
            return Err(ContractError::InvalidRequest(
                "batch byte limit exceeded".to_owned(),
            ));
        }
        if self.idempotency_key.trim().is_empty() || self.idempotency_key.len() > 512 {
            return Err(ContractError::InvalidRequest(
                "idempotency_key is empty".to_owned(),
            ));
        }
        if self.expected_head.stream_id != self.stream_id {
            return Err(ContractError::InvalidRequest(
                "expected_head belongs to another stream".to_owned(),
            ));
        }
        if events.is_empty() {
            return Err(ContractError::InvalidRequest(
                "empty batches are not appendable".to_owned(),
            ));
        }
        let mut event_ids = std::collections::HashSet::new();
        for event in events {
            event.validate_for_append()?;
            if event.stream_id != self.stream_id {
                return Err(ContractError::InvalidEnvelope(
                    "event belongs to another stream".to_owned(),
                ));
            }
            if !event_ids.insert(event.event_id.clone()) {
                return Err(ContractError::InvalidRequest(
                    "event_id is duplicated in batch".to_owned(),
                ));
            }
        }
        let mut payload_ids = std::collections::HashSet::new();
        for payload in &self.payloads {
            payload.validate()?;
            if !payload_ids.insert(payload.payload_id.clone()) {
                return Err(ContractError::InvalidRequest(
                    "payload_id is duplicated in batch".to_owned(),
                ));
            }
        }
        let payload_codecs: std::collections::HashMap<_, _> = self
            .payloads
            .iter()
            .map(|payload| (payload.payload_id.clone(), payload.codec.as_str()))
            .collect();
        for event in events {
            for reference in event.body.data.stored_refs()? {
                if let Some(actual_codec) = payload_codecs.get(&reference.payload_id)
                    && *actual_codec != reference.expected_codec
                {
                    return Err(ContractError::InvalidPayload(format!(
                        "payload {} codec does not match its event reference",
                        reference.payload_id
                    )));
                }
            }
        }
        Ok(())
    }

    pub fn commitment(&self) -> Result<Digest, ContractError> {
        // Bind retry bytes directly without storing a content digest in each
        // payload or reference. Hash binary bodies as bytes, not JSON arrays.
        #[derive(Serialize)]
        struct Commitment<'a> {
            stream_id: &'a SessionStreamId,
            idempotency_key: &'a str,
            events: Vec<SessionEvent>,
            payloads: Vec<StoredPayloadRef>,
        }
        let mut events = self.events.clone();
        for event in &mut events {
            event.sequence = 0;
            event.committed_at = 0;
        }
        self.validate_events(&events)?;
        let mut hash = Sha256::new();
        hash.update(canonical_json(&Commitment {
            stream_id: &self.stream_id,
            idempotency_key: &self.idempotency_key,
            events,
            payloads: self.payloads.iter().map(StoredPayloadRef::from).collect(),
        })?);
        for payload in &self.payloads {
            // Frame each body so different payload boundaries cannot share
            // the same concatenated bytes. Length is derived, never stored.
            hash.update((payload.body.len() as u64).to_le_bytes());
            hash.update(&payload.body);
        }
        Ok(Digest::from(hex_encode(&hash.finalize())))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppendReceipt {
    pub first: EventCursor,
    pub last: EventCursor,
    pub event_ids: Vec<EventId>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventPage {
    pub stream_id: SessionStreamId,
    pub after: EventCursor,
    pub through: EventCursor,
    pub events: Vec<SessionEvent>,
    /// Original canonical envelope bytes, retained for forward-compatible
    /// Unknown/Other decoding and export.
    pub raw_events: Vec<Vec<u8>>,
    pub has_more: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PayloadRead {
    Present(PayloadRecord),
    ErasurePending,
    Redacted,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ContractError {
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("invalid envelope: {0}")]
    InvalidEnvelope(String),
    #[error("invalid body: {0}")]
    InvalidBody(String),
    #[error("invalid payload: {0}")]
    InvalidPayload(String),
    #[error("payload conflict: {0}")]
    PayloadConflict(String),
    #[error("unsupported schema version: {0}")]
    UnsupportedSchema(u32),
    #[error("encoding failed: {0}")]
    Encoding(String),
}

#[derive(Debug, thiserror::Error)]
pub enum AppendError {
    #[error(transparent)]
    Contract(#[from] ContractError),
    #[error("head conflict: expected {expected}, current {current}")]
    HeadConflict { expected: u64, current: u64 },
    #[error("idempotency conflict for key {0}")]
    IdempotencyConflict(String),
    #[error("invalid state transition: {0}")]
    InvalidTransition(String),
    #[error("invalid event reference: {0}")]
    InvalidReference(String),
    #[error("writer fenced: {0}")]
    WriterFenced(String),
    #[error("reference set changed while validating: {0}")]
    ReferenceConflict(String),
    #[error("unresolved reference reachability: {0}")]
    UnresolvedReachability(String),
    #[error("unsupported schema: {0}")]
    UnsupportedSchema(String),
    #[error("storage unavailable: {0}")]
    StorageUnavailable(String),
    #[error("commit outcome is unknown: {0}")]
    CommitOutcomeUnknown(String),
    #[error("corrupt storage: {0}")]
    Corrupt(String),
}

#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    #[error("unsupported schema: {0}")]
    UnsupportedSchema(String),
    #[error("history gap: {0}")]
    Gap(String),
    #[error("corrupt storage: {0}")]
    Corrupt(String),
    #[error("payload missing: {0}")]
    PayloadMissing(String),
    #[error("original payload was erased: {0}")]
    OriginalPayloadErased(String),
    #[error("access denied: {0}")]
    AccessDenied(String),
    #[error("payload too large for requested page")]
    TooLarge,
    #[error("storage unavailable: {0}")]
    StorageUnavailable(String),
}

/// The storage boundary. Implementations must be append-only and must return
/// the same receipt for a retry with the same commitment.
pub trait SessionEventStore: Send + Sync {
    fn append_batch(&self, request: AppendRequest) -> Result<AppendReceipt, AppendError>;
    /// Resolve logical membership from immutable stream origins. A derived
    /// agent shares its parent's logical session but has its own ordering.
    /// This lookup does not authorize access to either stream.
    fn session_id(&self, stream: &SessionStreamId) -> Result<SessionId, ReadError> {
        let mut current = *stream;
        let mut seen = std::collections::HashSet::new();
        loop {
            if !seen.insert(current) {
                return Err(ReadError::Corrupt("cyclic stream membership".into()));
            }
            let page = self.read_page(&current, &EventCursor::beginning(current), None, 1)?;
            let origin = page
                .events
                .first()
                .ok_or_else(|| ReadError::Gap("stream origin missing".into()))?;
            match &origin.body.data {
                EventData::SessionStarted { session_id, .. } => return Ok(session_id.clone()),
                EventData::DerivedSessionStarted { .. } => {
                    let cause = origin
                        .causation_id
                        .as_ref()
                        .ok_or_else(|| ReadError::Corrupt("derived stream cause missing".into()))?;
                    let parent = self
                        .read_event(cause)?
                        .ok_or_else(|| ReadError::Gap("derived stream parent missing".into()))?;
                    if !matches!(parent.body.data, EventData::ChildInvocationRequested { .. }) {
                        return Err(ReadError::Corrupt(
                            "derived stream parent is not a child invocation".into(),
                        ));
                    }
                    current = parent.stream_id;
                }
                _ => return Err(ReadError::Corrupt("invalid stream origin".into())),
            }
        }
    }
    /// Resolve immutable event relationships from their canonical source.
    /// This internal lookup does not authorize a viewer or expose a writer.
    fn read_event(&self, event_id: &EventId) -> Result<Option<SessionEvent>, ReadError>;
    /// A disposable lookup over immutable events, never an independent
    /// context/status owner. Backends may index these canonical coordinates.
    fn read_latest_event(
        &self,
        stream: &SessionStreamId,
        branch: &BranchId,
        turn: Option<&TurnId>,
        kind: &EventKind,
    ) -> Result<Option<SessionEvent>, ReadError> {
        let mut through = self.head(stream)?;
        while through.sequence > 0 {
            let after = EventCursor {
                stream_id: *stream,
                sequence: through.sequence.saturating_sub(256),
            };
            let page = self.read_page(stream, &after, Some(&through), 256)?;
            if let Some(event) = page.events.into_iter().rev().find(|event| {
                event.branch_id.as_ref() == Some(branch)
                    && turn.is_none_or(|turn| event.turn_id.as_ref() == Some(turn))
                    && event.body.kind() == *kind
            }) {
                return Ok(Some(event));
            }
            through = after;
        }
        Ok(None)
    }
    fn read_page(
        &self,
        stream_id: &SessionStreamId,
        after: &EventCursor,
        through: Option<&EventCursor>,
        max_events: usize,
    ) -> Result<EventPage, ReadError>;
    fn head(&self, stream_id: &SessionStreamId) -> Result<EventCursor, ReadError>;
    fn lookup_receipt(
        &self,
        stream: &SessionStreamId,
        key: &str,
    ) -> Result<Option<AppendReceipt>, ReadError>;
    fn read_payload(&self, payload_id: &PayloadId) -> Result<PayloadRead, ReadError>;
    /// Freeze all scopes reaching the leaves under the backend snapshot lock.
    fn erasure_scope(
        &self,
        targets: &[StoredPayloadRef],
    ) -> Result<(Vec<SessionStreamId>, Digest), AppendError>;
}

fn validate_id(value: &str) -> Result<(), ContractError> {
    if value.is_empty()
        || value.len() > 256
        || !value
            .chars()
            .all(|character| character.is_alphanumeric() || matches!(character, '-' | '_' | '.'))
        || matches!(value, "." | "..")
    {
        return Err(ContractError::InvalidRequest(
            "identifier must be non-empty, <=256 bytes, and path-free".to_owned(),
        ));
    }
    Ok(())
}

fn now_millis() -> Timestamp {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

/// Protocol encoding: recursively sorted object keys, serde JSON integer and
/// string representations, no whitespace. Binary payloads are hashed as bytes.
pub fn canonical_json(value: &impl Serialize) -> Result<Vec<u8>, ContractError> {
    fn sort(value: &mut Value) {
        match value {
            Value::Object(object) => {
                object.sort_keys();
                for child in object.values_mut() {
                    sort(child);
                }
            }
            Value::Array(items) => {
                for child in items {
                    sort(child);
                }
            }
            _ => {}
        }
    }
    let mut value =
        serde_json::to_value(value).map_err(|error| ContractError::Encoding(error.to_string()))?;
    sort(&mut value);
    serde_json::to_vec(&value).map_err(|error| ContractError::Encoding(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_stream_resolution_is_stable_without_changing_logical_identity() {
        let session_id = SessionId::from("conversation-abc");
        let root = SessionStreamId::for_session(&session_id).expect("root stream");
        assert_eq!(
            root,
            SessionStreamId::from_key("conversation-abc").expect("same root")
        );
        assert_eq!(session_id.as_str(), "conversation-abc");
        assert_eq!(
            SessionStreamId::parse(root.to_string()).expect("UUID"),
            root
        );
        assert_ne!(
            root,
            SessionStreamId::from_key("conversation-other").expect("other root")
        );
    }

    #[test]
    fn authentication_observation_contains_attribution_without_credential_state() {
        use crate::principal::{AuthMethod, AuthenticatedIdentity, Principal};
        let identity = AuthenticatedIdentity::shared_operator(AuthMethod::SharedOperator)
            .with_provider_alias("test-provider")
            .with_mfa_verified(true)
            .with_expires_at(123)
            .with_revalidate_by(100)
            .with_claims(serde_json::Map::from_iter([(
                "private_claim".into(),
                serde_json::json!("test"),
            )]));
        let value = serde_json::to_value(AuthenticationObservation::from(
            &Principal::from_identity(&identity),
        ))
        .unwrap();
        assert_eq!(value["auth_provider_alias"], "test-provider");
        assert_eq!(value["mfa_verified"], true);
        assert_eq!(value.as_object().unwrap().len(), 5);
        for excluded in [
            "claims",
            "expires_at",
            "revalidate_by",
            "grants",
            "token",
            "id",
        ] {
            assert!(value.get(excluded).is_none());
        }
    }

    #[test]
    fn oidc_audit_uses_canonical_subjects_independently_of_provider_aliases() {
        use crate::principal::{
            ActorKind, AuthMethod, AuthenticatedIdentity, IdentitySubject, Principal,
        };
        for subject in [
            IdentitySubject::Oidc {
                issuer: "https://issuer.invalid".into(),
                subject: "test-subject".into(),
            },
            IdentitySubject::Service {
                issuer: "https://issuer.invalid".into(),
                client_id: "test-client".into(),
            },
        ] {
            let identity = AuthenticatedIdentity::new(subject.clone(), AuthMethod::Oidc)
                .with_provider_alias("before");
            let principal = Principal::from_identity(&identity);
            let renamed = Principal::from_identity(&identity.with_provider_alias("after"));
            assert_eq!(principal.id, renamed.id);
            assert_eq!(principal.id, subject.principal_id());
            let observation = AuthenticationObservation::from(&renamed);
            assert_eq!(observation.auth_provider_alias.as_deref(), Some("after"));
            assert_eq!(observation.trust_domain, "https://issuer.invalid");
            assert_eq!(observation.auth_method, AuthMethod::Oidc);
            assert_eq!(
                observation.actor_kind,
                if matches!(subject, IdentitySubject::Service { .. }) {
                    ActorKind::Service
                } else {
                    ActorKind::Human
                }
            );
            let bytes = serde_json::to_vec(&observation).unwrap();
            assert_eq!(
                serde_json::from_slice::<AuthenticationObservation>(&bytes).unwrap(),
                observation
            );
        }
    }

    #[test]
    fn event_kind_is_in_the_outer_envelope() {
        let stream = SessionStreamId::new();
        let event = SessionEvent::typed(
            stream,
            EventData::SessionStarted {
                session_id: SessionId::from(stream.to_string()),
                owning_agent: "fixture".into(),
                capture_mode: CaptureMode::Native,
                owner_principal_id: None,
            },
            EventActor::default(),
        )
        .expect("event");
        let value = serde_json::to_value(&event).expect("envelope");
        assert_eq!(value["kind"], "session_started");
        assert!(value["body"].get("kind").is_none());
        assert_eq!(
            serde_json::from_value::<SessionEvent>(value.clone()).expect("round trip"),
            event
        );
        let mut future = value.clone();
        future["kind"] = serde_json::json!("future_observation");
        future["body"]["codec_version"] = serde_json::json!(9);
        future["body"]["extension"] = serde_json::json!({"preserve": true});
        let decoded: SessionEvent = serde_json::from_value(future.clone()).expect("future event");
        assert_eq!(decoded.body.raw_kind(), "future_observation");
        assert_eq!(serde_json::to_value(decoded).expect("round trip"), future);
        let mut duplicate = value;
        duplicate["body"]["kind"] = serde_json::json!("session_closed");
        assert!(serde_json::from_value::<SessionEvent>(duplicate).is_err());
    }

    #[test]
    fn unknown_types_and_codecs_keep_their_original_body() {
        for (kind, codec_version) in [("future_observation", 1), ("session_started", 9)] {
            let body = serde_json::json!({
                "codec_version": codec_version, "kind": kind,
                "fields": {"opaque": [1, 2, 3]}, "extension": {"future": true}
            });
            let decoded: EventBody = serde_json::from_value(body.clone()).expect("future body");
            assert_eq!(decoded.kind(), EventKind::Unknown);
            assert_eq!(decoded.raw_kind(), kind);
            assert_eq!(decoded.fields()["opaque"], serde_json::json!([1, 2, 3]));
            assert_eq!(serde_json::to_value(&decoded).expect("round trip"), body);
            assert!(
                decoded.validate().is_err(),
                "unknown bodies remain read-only"
            );
        }
    }

    #[test]
    fn payload_body_is_validated() {
        let payload = PayloadRecord::new(PayloadId::new(), "text".to_owned(), b"hello".to_vec())
            .expect("valid payload");
        assert_eq!(payload.body, b"hello");
        payload.validate().expect("valid payload");
        let record = serde_json::to_value(&payload).expect("record");
        let reference = serde_json::to_value(StoredPayloadRef::from(&payload)).expect("reference");
        for value in [record, reference] {
            assert!(value.get("body_digest").is_none());
            assert!(value.get("byte_len").is_none());
        }
        assert_eq!(
            serde_json::to_value(StoredPayloadRef::from(&payload)).expect("reference")["codec"],
            "text"
        );
    }

    #[test]
    fn append_rejects_a_reference_codec_mismatch_without_changing_wire_shape() {
        let stream = SessionStreamId::new();
        let payload = PayloadRecord::json("session.text/v1", &"hello").expect("payload");
        let event = SessionEvent::typed(
            stream,
            EventData::SessionMetadataChanged {
                field: "title".into(),
                new_value_ref: StoredPayloadRef {
                    payload_id: payload.payload_id.clone(),
                    expected_codec: "session.bytes/v1".into(),
                },
            },
            EventActor::default(),
        )
        .expect("event");
        let request = AppendRequest {
            stream_id: stream,
            expected_head: EventCursor::beginning(stream),
            idempotency_key: "codec-mismatch".into(),
            events: vec![event],
            payloads: vec![payload],
            erasure_reference_commitment: None,
        };
        assert!(matches!(
            request.validate(),
            Err(ContractError::InvalidPayload(message))
                if message.contains("codec does not match")
        ));
    }

    #[test]
    fn invocation_events_require_invocation_id() {
        let stream = SessionStreamId::new();
        let event = SessionEvent::new(
            stream,
            EventKind::ProviderAttemptStarted,
            serde_json::json!({"prepared_event_id":"prepared"}),
            EventActor::default(),
        )
        .expect("construction can be completed before invocation binding");
        assert!(event.validate_for_append().is_err());
    }

    #[test]
    fn request_commitment_binds_payload_metadata() {
        let stream = SessionStreamId::new();
        let payload =
            PayloadRecord::new(PayloadId::new(), "session.bytes/v1".into(), vec![1; 1024])
                .expect("payload");
        let event = SessionEvent::typed(
            stream,
            EventData::SessionStarted {
                session_id: SessionId::from(stream.to_string()),
                owning_agent: "fixture".into(),
                capture_mode: CaptureMode::Native,
                owner_principal_id: None,
            },
            EventActor::default(),
        )
        .expect("root");
        let request = AppendRequest {
            stream_id: stream,
            expected_head: EventCursor::beginning(stream),
            idempotency_key: "fixture".into(),
            events: vec![event],
            payloads: vec![payload],
            erasure_reference_commitment: None,
        };
        let original = request.commitment().expect("commitment");
        let mut forged = request.clone();
        forged.payloads[0].body[0] = 2;
        assert_ne!(original, forged.commitment().expect("changed bytes"));
        let mut split = request.clone();
        split.payloads = vec![
            PayloadRecord::new(PayloadId::new(), "session.bytes/v1".into(), b"ab".to_vec())
                .expect("first"),
            PayloadRecord::new(PayloadId::new(), "session.bytes/v1".into(), b"c".to_vec())
                .expect("second"),
        ];
        let mut shifted = split.clone();
        shifted.payloads[0].body = b"a".to_vec();
        shifted.payloads[1].body = b"bc".to_vec();
        assert_ne!(
            split.commitment().expect("split"),
            shifted.commitment().expect("shifted")
        );
        let mut changed = request.clone();
        changed.payloads[0] = PayloadRecord::new(
            changed.payloads[0].payload_id.clone(),
            "session.bytes/v1".into(),
            vec![2; 1024],
        )
        .expect("changed");
        assert_ne!(original, changed.commitment().expect("changed commitment"));
        changed = request;
        changed.payloads[0].codec = "session.text/v1".into();
        assert_ne!(original, changed.commitment().expect("codec commitment"));
    }

    #[test]
    fn request_commitment_excludes_backend_fields() {
        let stream = SessionStreamId::new();
        let mut event = SessionEvent::new(
            stream,
            EventKind::SessionStarted,
            serde_json::json!({"session_id":stream.to_string(),"owning_agent":"test","capture_mode":"native"}),
            EventActor::default(),
        )
        .expect("event");
        let request = AppendRequest {
            stream_id: stream,
            expected_head: EventCursor::beginning(stream),
            idempotency_key: "input-1".to_owned(),
            events: vec![event.clone()],
            payloads: Vec::new(),
            erasure_reference_commitment: None,
        };
        let first = request.commitment().expect("commitment");
        event.sequence = 99;
        event.committed_at = 42;
        let changed = AppendRequest {
            events: vec![event],
            ..request
        };
        assert_eq!(first, changed.commitment().expect("commitment"));
    }
}

#[cfg(test)]
mod published_cursor_tests {
    use super::*;

    #[test]
    fn cursor_round_trips_with_the_stream_and_advances_one_event() {
        let stream_id = SessionStreamId(Uuid::from_u128(1));
        let mut cursor = EventCursor::beginning(stream_id);
        cursor
            .advance(EventCursor {
                stream_id,
                sequence: 1,
            })
            .unwrap();
        let wire =
            serde_json::json!({"stream_id":"00000000-0000-0000-0000-000000000001","sequence":1});
        assert_eq!(serde_json::to_value(cursor).unwrap(), wire);
        assert_eq!(serde_json::from_value::<EventCursor>(wire).unwrap(), cursor);
    }

    #[test]
    fn a_gap_duplicate_wrong_stream_or_wraparound_preserves_the_cursor() {
        let stream_id = SessionStreamId(Uuid::from_u128(1));
        let original = EventCursor {
            stream_id,
            sequence: 2,
        };
        for sequence in [0, 1, 2, 4] {
            let mut cursor = original;
            assert_eq!(
                cursor.advance(EventCursor {
                    stream_id,
                    sequence
                }),
                Err(CursorError::Discontinuous {
                    previous: 2,
                    received: sequence
                })
            );
            assert_eq!(cursor, original);
        }
        let mut cursor = original;
        assert_eq!(
            cursor.advance(EventCursor {
                stream_id: SessionStreamId(Uuid::from_u128(2)),
                sequence: 3
            }),
            Err(CursorError::WrongStream {
                expected: stream_id,
                received: SessionStreamId(Uuid::from_u128(2)),
            })
        );
        assert_eq!(cursor, original);
        let mut last = EventCursor {
            stream_id,
            sequence: u64::MAX - 1,
        };
        last.advance(EventCursor {
            stream_id,
            sequence: u64::MAX,
        })
        .unwrap();
        assert!(last.advance(EventCursor::beginning(stream_id)).is_err());
        assert_eq!(last.sequence, u64::MAX);
    }

    #[test]
    fn rejects_malformed_stream_identity_on_the_wire() {
        let wire = serde_json::json!({"stream_id":"invalid","sequence":1});
        assert!(serde_json::from_value::<EventCursor>(wire).is_err());
    }
}
