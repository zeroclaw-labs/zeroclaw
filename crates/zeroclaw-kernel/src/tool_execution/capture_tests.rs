use super::*;
use std::sync::{Arc, Mutex};
use zeroclaw_api::{
    media::{AttachmentKind, AttachmentReference},
    session_events::{
        AppendReceipt, EventCursor, EventData, EventId, PayloadRecord, SessionStreamId,
        capture::{self, ToolObservationPort},
    },
    tool::{ToolExecutionCancelled, ToolOutput, ToolResult},
};

type Observations = Vec<(EventData, Vec<PayloadRecord>)>;
struct Observation {
    events: Mutex<Observations>,
    already_settled: bool,
    fail_append: bool,
    started: EventId,
}
impl Observation {
    fn new(already_settled: bool, fail_append: bool) -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Vec::new()),
            already_settled,
            fail_append,
            started: EventId::new(),
        })
    }
}
#[async_trait::async_trait]
impl ToolObservationPort for Observation {
    fn started_event_id(&self) -> EventId {
        self.started.clone()
    }
    async fn has_outcome(&self) -> anyhow::Result<bool> {
        Ok(self.already_settled || !self.events.lock().unwrap().is_empty())
    }
    async fn observe(
        &self,
        event: EventData,
        payloads: Vec<PayloadRecord>,
    ) -> anyhow::Result<AppendReceipt> {
        anyhow::ensure!(!self.fail_append, "append unavailable");
        self.events.lock().unwrap().push((event, payloads));
        let cursor = EventCursor {
            stream_id: SessionStreamId::new(),
            sequence: 1,
        };
        Ok(AppendReceipt {
            first: cursor,
            last: cursor,
            event_ids: vec![EventId::new()],
        })
    }
}

#[tokio::test]
async fn raw_result_is_observed_before_presentation_with_declared_media() {
    for success in [true, false] {
        let port = Observation::new(false, false);
        let attachment = AttachmentReference {
            kind: AttachmentKind::Image,
            target: "declared.png".into(),
        };
        let body = "literal [IMAGE:body.png] api_key=synthetic-value";
        let output = ToolOutput::json_with_text(serde_json::json!({"value":42}), body)
            .with_attachment(attachment.clone());
        let result = ToolResult {
            output,
            success,
            error: (!success).then(|| "fixture failure detail".into()),
        };
        let observed = observe_tool_execution(port.clone(), async {
            assert!(capture::current_tool_observation().is_some());
            Ok(result)
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(observed.output.as_str(), body);
        let events = port.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        let (event, payloads) = &events[0];
        let raw: serde_json::Value = serde_json::from_slice(&payloads[0].body).unwrap();
        assert_eq!(raw["output"], body);
        assert_eq!(raw["data"], serde_json::json!({"value":42}));
        assert_eq!(raw["attachments"], serde_json::json!([attachment]));
        assert_eq!(raw["success"], success);
        match event {
            EventData::ToolEffectCompleted { result_ref, .. } => {
                assert!(success);
                assert_eq!(result_ref.payload_id, payloads[0].payload_id);
            }
            EventData::ToolEffectFailed {
                error_ref,
                partial_result_ref: Some(raw_ref),
                ..
            } => {
                assert!(!success);
                assert_eq!(raw_ref.payload_id, payloads[0].payload_id);
                assert_eq!(error_ref.payload_id, payloads[1].payload_id);
                let error: serde_json::Value = serde_json::from_slice(&payloads[1].body).unwrap();
                assert_eq!(error["detail"], "fixture failure detail");
            }
            other => panic!("unexpected terminal observation: {other:?}"),
        }
    }
}

#[tokio::test]
async fn opaque_adapter_error_stops_execution_and_retains_unknown_outcome_detail() {
    let port = Observation::new(false, false);
    let error = observe_tool_execution(port.clone(), async {
        anyhow::bail!("opaque fixture failure")
    })
    .await
    .unwrap_err();
    assert!(capture::is_capture_stopped(&error));
    let events = port.events.lock().unwrap();
    let (event, payloads) = &events[0];
    let EventData::InvocationOutcomeUnknown {
        last_observed_event_id,
        reason_key,
        error_ref: Some(error_ref),
        ..
    } = event
    else {
        panic!("opaque error must retain an unknown external outcome");
    };
    assert_eq!(last_observed_event_id, &port.started);
    assert_eq!(reason_key, "tool_external_outcome_unverified");
    assert_eq!(error_ref.payload_id, payloads[0].payload_id);
    let detail: serde_json::Value = serde_json::from_slice(&payloads[0].body).unwrap();
    assert_eq!(detail["detail"], "opaque fixture failure");
}

#[tokio::test]
async fn cancelled_wait_does_not_claim_the_external_effect_stopped() {
    let port = Observation::new(false, false);
    let error = observe_tool_execution(port.clone(), async { Err(ToolExecutionCancelled.into()) })
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.is::<ToolExecutionCancelled>());
    let events = port.events.lock().unwrap();
    assert!(
        matches!(&events[0].0, EventData::InvocationOutcomeUnknown { reason_key, .. } if reason_key == "tool_wait_cancelled")
    );
}

#[tokio::test]
async fn panic_is_unknown_and_never_persists_the_panic_payload() {
    let port = Observation::new(false, false);
    let error = observe_tool_execution(port.clone(), async { panic!("untrusted panic fixture") })
        .await
        .unwrap_err();
    assert!(capture::is_capture_stopped(&error));
    assert!(error.chain().any(|cause| cause.is::<ToolAdapterPanicked>()));
    let events = port.events.lock().unwrap();
    assert!(
        matches!(&events[0].0, EventData::InvocationOutcomeUnknown { reason_key, .. } if reason_key == "tool_adapter_panic")
    );
    assert!(events[0].1.is_empty());
    assert!(!format!("{error:#}").contains("untrusted panic fixture"));
}

#[tokio::test]
async fn an_existing_verified_outcome_is_not_overwritten() {
    let port = Observation::new(true, false);
    observe_tool_execution(port.clone(), async { Ok(ToolResult::ok("done")) })
        .await
        .unwrap()
        .unwrap();
    assert!(port.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn observation_failure_stops_native_execution() {
    let port = Observation::new(false, true);
    let error = observe_tool_execution(port, async { Ok(ToolResult::ok("done")) })
        .await
        .unwrap_err();
    assert!(capture::is_capture_stopped(&error));
}
