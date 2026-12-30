//! Rebuildable protocol-coordinate and component-offset admission index.
use super::index::OverlayMap;
use super::payloads::StoredPayload;
use super::*;
use crate::model_provider::ProviderContentPosition;
use std::collections::HashMap;

/// Order segments only when their coordinates establish a complete order.
/// Mixing item-level and part-level coordinates within one item is ambiguous.
pub fn order_provider_segments<T>(
    segments: &mut [T],
    position: impl Fn(&T) -> Option<&ProviderContentPosition>,
) -> bool {
    let mut shapes = HashMap::new();
    for segment in segments.iter() {
        let Some(coordinate) = position(segment) else {
            return false;
        };
        let indexed = coordinate.content_index.is_some();
        if shapes
            .insert(coordinate.output_index, indexed)
            .is_some_and(|previous| previous != indexed)
        {
            return false;
        }
    }
    segments.sort_by(|left, right| position(left).cmp(&position(right)));
    true
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum BlockKey {
    Protocol(ProviderContentPosition),
    Indexed(usize),
}
type ComponentKey = (InvocationId, BlockKey, String);

#[derive(Clone)]
struct IndexedBlock {
    descriptor: StoredPayloadRef,
    finalized: bool,
}

#[derive(Clone)]
struct Segment {
    position: Option<ProviderContentPosition>,
    reference: StoredPayloadRef,
}

#[derive(Default)]
pub(super) struct ObservationIndex {
    components: HashMap<ComponentKey, Option<u64>>,
    segments: HashMap<(InvocationId, usize), Segment>,
    lengths: HashMap<InvocationId, usize>,
    indexed_blocks: HashMap<(InvocationId, usize), IndexedBlock>,
}
pub(super) struct ObservationDelta {
    components: HashMap<ComponentKey, Option<u64>>,
    segments: HashMap<(InvocationId, usize), Segment>,
    lengths: HashMap<InvocationId, usize>,
    indexed_blocks: HashMap<(InvocationId, usize), IndexedBlock>,
}

fn decode<T: serde::de::DeserializeOwned>(
    payloads: &OverlayMap<'_, PayloadId, StoredPayload>,
    reference: &StoredPayloadRef,
    codec: &str,
) -> Result<T, AppendError> {
    if reference.expected_codec != codec {
        return Err(AppendError::InvalidReference(
            "provider observation codec mismatch".into(),
        ));
    }
    let row = payloads.get(&reference.payload_id).ok_or_else(|| {
        AppendError::InvalidReference("provider observation payload missing".into())
    })?;
    serde_json::from_slice(
        row.body
            .as_deref()
            .ok_or_else(|| AppendError::Corrupt("provider observation structure missing".into()))?,
    )
    .map_err(|error| AppendError::InvalidReference(error.to_string()))
}

fn payload_len(
    payloads: &OverlayMap<'_, PayloadId, StoredPayload>,
    reference: &StoredPayloadRef,
    body_length: &dyn Fn(&PayloadId) -> Result<Option<u64>, AppendError>,
) -> Result<Option<u64>, AppendError> {
    let row = payloads
        .get(&reference.payload_id)
        .ok_or_else(|| AppendError::InvalidReference("provider payload missing".into()))?;
    let length = row
        .body
        .as_ref()
        .map(|body| {
            u64::try_from(body.len())
                .map_err(|_| AppendError::InvalidReference("provider payload is too large".into()))
        })
        .transpose()?;
    match length {
        Some(length) => Ok(Some(length)),
        None => body_length(&reference.payload_id),
    }
}

fn component_end(offset: u64, length: Option<u64>) -> Result<Option<u64>, AppendError> {
    length
        .map(|length| {
            offset.checked_add(length).ok_or_else(|| {
                AppendError::InvalidReference("provider component offset overflow".into())
            })
        })
        .transpose()
}

impl ObservationIndex {
    pub(super) fn observe_committed(
        &mut self,
        events: &[SessionEvent],
        payloads: &HashMap<PayloadId, StoredPayload>,
        body_length: &dyn Fn(&PayloadId) -> Result<Option<u64>, AppendError>,
    ) -> Result<(), AppendError> {
        let delta = self.plan_inner(events, &OverlayMap::new(payloads), false, body_length)?;
        self.commit(delta);
        Ok(())
    }
    pub(super) fn commit(&mut self, delta: ObservationDelta) {
        self.components.extend(delta.components);
        self.segments.extend(delta.segments);
        self.lengths.extend(delta.lengths);
        self.indexed_blocks.extend(delta.indexed_blocks);
    }
    pub(super) fn plan(
        &self,
        events: &[SessionEvent],
        payloads: &OverlayMap<'_, PayloadId, StoredPayload>,
    ) -> Result<ObservationDelta, AppendError> {
        self.plan_inner(events, payloads, true, &|_| Ok(None))
    }
    fn plan_inner(
        &self,
        events: &[SessionEvent],
        payloads: &OverlayMap<'_, PayloadId, StoredPayload>,
        strict: bool,
        body_length: &dyn Fn(&PayloadId) -> Result<Option<u64>, AppendError>,
    ) -> Result<ObservationDelta, AppendError> {
        let mut components = OverlayMap::new(&self.components);
        let mut segments = OverlayMap::new(&self.segments);
        let mut lengths = OverlayMap::new(&self.lengths);
        let mut indexed_blocks = OverlayMap::new(&self.indexed_blocks);
        for event in events {
            let Some(invocation) = &event.invocation_id else {
                continue;
            };
            if let EventData::ProviderResponseProgressObserved { observation_ref } =
                &event.body.data
            {
                let observation: ProviderObservationPayload =
                    decode(payloads, observation_ref, "session.provider-observation/v1")?;
                for operation in observation.operations {
                    let (position, reference) = match operation {
                        ProviderObservation::ProtocolSegmentObserved {
                            position,
                            component: declared,
                            byte_offset,
                            segment_ref,
                        } => {
                            let block: ResponseBlock =
                                decode(payloads, &segment_ref, "session.evidence/v1")?;
                            let (kind, bytes) = block.component();
                            if declared != kind {
                                return Err(AppendError::InvalidReference(
                                    "provider component kind mismatch".into(),
                                ));
                            }
                            let key = (
                                invocation.clone(),
                                BlockKey::Protocol(position.clone()),
                                declared,
                            );
                            let expected = components.get(&key).copied().unwrap_or(Some(0));
                            if strict && expected.is_none() {
                                return Err(AppendError::InvalidReference(
                                    "provider component bytes unavailable".into(),
                                ));
                            }
                            if expected.is_some_and(|expected| byte_offset != expected) {
                                return Err(AppendError::InvalidTransition(
                                    "provider component gap or overlap".into(),
                                ));
                            }
                            let end = component_end(
                                byte_offset,
                                payload_len(payloads, bytes, body_length)?,
                            )?;
                            components.insert(key, end);
                            (Some(position), segment_ref)
                        }
                        ProviderObservation::BlockOpened {
                            block_index,
                            descriptor_ref,
                        } => {
                            let key = (invocation.clone(), block_index);
                            if strict && indexed_blocks.get(&key).is_some() {
                                return Err(AppendError::InvalidTransition(
                                    "provider block already opened".into(),
                                ));
                            }
                            let _: ResponseBlock =
                                decode(payloads, &descriptor_ref, "session.evidence/v1")?;
                            indexed_blocks.insert(
                                key,
                                IndexedBlock {
                                    descriptor: descriptor_ref,
                                    finalized: false,
                                },
                            );
                            continue;
                        }
                        ProviderObservation::BytesAppended {
                            block_index,
                            component: declared,
                            byte_offset,
                            bytes_ref,
                        } => {
                            let key = (invocation.clone(), block_index);
                            let Some(open) = indexed_blocks.get(&key) else {
                                if strict {
                                    return Err(AppendError::InvalidTransition(
                                        "provider bytes require opened block".into(),
                                    ));
                                }
                                continue;
                            };
                            if strict && open.finalized {
                                return Err(AppendError::InvalidTransition(
                                    "provider bytes after finalized block".into(),
                                ));
                            }
                            let block: ResponseBlock =
                                decode(payloads, &open.descriptor, "session.evidence/v1")?;
                            let (kind, expected_bytes) = block.component();
                            let kind = if kind == "reasoning_finalized" {
                                "reasoning"
                            } else {
                                kind
                            };
                            if strict && (declared != kind || &bytes_ref != expected_bytes) {
                                return Err(AppendError::InvalidReference(
                                    "provider bytes do not match opened descriptor".into(),
                                ));
                            }
                            let component_key =
                                (invocation.clone(), BlockKey::Indexed(block_index), declared);
                            let expected =
                                components.get(&component_key).copied().unwrap_or(Some(0));
                            if strict && expected.is_none() {
                                return Err(AppendError::InvalidReference(
                                    "provider component bytes unavailable".into(),
                                ));
                            }
                            if strict && expected.is_some_and(|expected| byte_offset != expected) {
                                return Err(AppendError::InvalidTransition(
                                    "provider component gap or overlap".into(),
                                ));
                            }
                            let end = component_end(
                                byte_offset,
                                payload_len(payloads, &bytes_ref, body_length)?,
                            )?;
                            components.insert(component_key, end);
                            continue;
                        }
                        ProviderObservation::BlockFinalized {
                            block_index,
                            finalized_block_ref,
                        } => {
                            let key = (invocation.clone(), block_index);
                            if let Some(open) = indexed_blocks.get_mut(&key) {
                                if strict
                                    && (open.finalized || open.descriptor != finalized_block_ref)
                                {
                                    return Err(AppendError::InvalidTransition(
                                        "provider block finalized twice or descriptor changed"
                                            .into(),
                                    ));
                                }
                                let block: ResponseBlock =
                                    decode(payloads, &finalized_block_ref, "session.evidence/v1")?;
                                let (kind, bytes) = block.component();
                                let kind = if kind == "reasoning_finalized" {
                                    "reasoning"
                                } else {
                                    kind
                                };
                                if strict
                                    && !matches!(kind, "tool_call" | "locator")
                                    && components
                                        .get(&(
                                            invocation.clone(),
                                            BlockKey::Indexed(block_index),
                                            kind.into(),
                                        ))
                                        .copied()
                                        .unwrap_or(Some(0))
                                        != payload_len(payloads, bytes, body_length)?
                                {
                                    return Err(AppendError::InvalidTransition(
                                        "provider finalized component is incomplete".into(),
                                    ));
                                }
                                open.finalized = true;
                            } else if strict {
                                return Err(AppendError::InvalidTransition(
                                    "provider finalization requires opened block".into(),
                                ));
                            }
                            (None, finalized_block_ref)
                        }
                        _ => continue,
                    };
                    let count = lengths.get(invocation).copied().unwrap_or(0) + 1;
                    if count > 16_384 {
                        return Err(AppendError::InvalidReference(
                            "provider segment limit exceeded".into(),
                        ));
                    }
                    segments.insert(
                        (invocation.clone(), count),
                        Segment {
                            position,
                            reference,
                        },
                    );
                    lengths.insert(invocation.clone(), count);
                }
            }
            let response = match &event.body.data {
                EventData::ProviderAttemptCompleted { response_ref, .. } => Some(response_ref),
                EventData::ProviderAttemptFailed {
                    partial_response_ref,
                    ..
                }
                | EventData::InvocationOutcomeUnknown {
                    observed_partial_ref: partial_response_ref,
                    ..
                } => partial_response_ref.as_ref(),
                _ => None,
            };
            if strict
                && matches!(event.body.data, EventData::ProviderAttemptCompleted { .. })
                && indexed_blocks
                    .iter()
                    .any(|((owner, _), block)| owner == invocation && !block.finalized)
            {
                return Err(AppendError::InvalidTransition(
                    "provider completed with unfinalized block".into(),
                ));
            }
            if let (Some(response), Some(count)) = (
                response.filter(|reference| reference.expected_codec == "session.response/v1"),
                lengths.get(invocation),
            ) {
                let response: ProviderResponsePayload =
                    decode(payloads, response, "session.response/v1")?;
                let mut ordered = (1..=*count)
                    .map(|ordinal| {
                        segments.get(&(invocation.clone(), ordinal)).ok_or_else(|| {
                            AppendError::Corrupt("provider observation segment index gap".into())
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                order_provider_segments(&mut ordered, |segment| segment.position.as_ref());
                let positioned = ordered.iter().any(|segment| segment.position.is_some());
                let expected: Vec<ResponseBlock> = ordered
                    .iter()
                    .map(|segment| decode(payloads, &segment.reference, "session.evidence/v1"))
                    .collect::<Result<_, _>>()?;
                if (positioned && response.blocks != expected)
                    || (!positioned && !response.blocks.starts_with(&expected))
                {
                    return Err(AppendError::InvalidReference(
                        "provider response order or segment references mismatch".into(),
                    ));
                }
            }
        }
        Ok(ObservationDelta {
            components: components.into_changes(),
            segments: segments.into_changes(),
            lengths: lengths.into_changes(),
            indexed_blocks: indexed_blocks.into_changes(),
        })
    }
}
