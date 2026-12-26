use zeroclaw_api::session_events::{projection::HistoryProjection, *};

fn origin(stream: SessionStreamId) -> SessionEvent {
    let mut event = SessionEvent::typed(
        stream,
        EventData::SessionStarted {
            session_id: SessionId::new(),
            owning_agent: "test-agent".into(),
            capture_mode: CaptureMode::Native,
            owner_principal_id: None,
        },
        EventActor::default(),
    )
    .unwrap();
    event.sequence = 1;
    event.committed_at = 1;
    event
}

fn page(after: EventCursor, events: Vec<SessionEvent>) -> EventPage {
    EventPage {
        stream_id: after.stream_id,
        through: EventCursor {
            stream_id: after.stream_id,
            sequence: events.last().unwrap().sequence,
        },
        after,
        events,
        raw_events: Vec::new(),
        has_more: false,
    }
}

#[test]
fn a_gap_does_not_publish_any_content_or_advance_the_prefix() {
    let stream = SessionStreamId::new();
    let root = origin(stream);
    let mut history = HistoryProjection::empty(stream);
    history
        .apply_page(&page(history.source_cursor, vec![root]))
        .unwrap();
    let prefix = history.source_cursor;
    let mut content = SessionEvent::typed(
        stream,
        EventData::AssistantContentRecorded {
            content_ref: StoredPayloadRef {
                payload_id: PayloadId::new(),
                expected_codec: "session.content/v1".into(),
            },
            provenance_refs: Vec::new(),
        },
        EventActor::default(),
    )
    .unwrap();
    content.sequence = 2;
    let mut discontinuous = SessionEvent::typed(
        stream,
        EventData::SessionClosed {
            reason_key: "test_close".into(),
        },
        EventActor::default(),
    )
    .unwrap();
    discontinuous.sequence = 4;
    assert!(
        history
            .apply_page(&page(prefix, vec![content.clone(), discontinuous]))
            .is_err()
    );
    assert_eq!(history.source_cursor, prefix);
    assert!(history.content.is_empty());
    history
        .apply_page(&page(prefix, vec![content.clone()]))
        .unwrap();
    assert_eq!(history.source_cursor.sequence, 2);
    assert_eq!(history.content[0].event_id, content.event_id);
}

#[test]
fn future_events_advance_ordering_but_remain_explicit_coverage_holes() {
    let stream = SessionStreamId::new();
    let root = origin(stream);
    let future_id = EventId::new();
    let mut wire = serde_json::to_value(&root).unwrap();
    wire["event_id"] = serde_json::to_value(&future_id).unwrap();
    wire["sequence"] = serde_json::json!(2);
    wire["kind"] = serde_json::json!("future_observation");
    wire["body"] = serde_json::json!({"codec_version":1,"fields":{"opaque":true}});
    let future: SessionEvent = serde_json::from_value(wire).unwrap();
    let mut history = HistoryProjection::empty(stream);
    history
        .apply_page(&page(history.source_cursor, vec![root, future]))
        .unwrap();
    assert_eq!(history.source_cursor.sequence, 2);
    assert_eq!(history.unknown_event_ids, vec![future_id]);
    assert!(history.content.is_empty());
    assert!(history.invocations.is_empty());
}
