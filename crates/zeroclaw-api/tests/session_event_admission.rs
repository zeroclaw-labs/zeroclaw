use zeroclaw_api::session_events::{lineage, rules, *};

fn origin() -> SessionEvent {
    let mut event = SessionEvent::typed(
        SessionStreamId::new(),
        EventData::SessionStarted {
            session_id: SessionId::new(),
            owning_agent: "test-agent".into(),
            capture_mode: CaptureMode::Native,
            owner_principal_id: None,
        },
        EventActor::default(),
    )
    .unwrap();
    event.branch_id = Some(BranchId::new());
    event.sequence = 1;
    event.committed_at = 1;
    event
}

fn reference(codec: &str) -> StoredPayloadRef {
    StoredPayloadRef {
        payload_id: PayloadId::new(),
        expected_codec: codec.into(),
    }
}

fn accepted(root: &SessionEvent) -> SessionEvent {
    let mut event = SessionEvent::typed(
        root.stream_id,
        EventData::TurnAccepted {
            input_ref: reference("session.content/v1"),
            ingress_ref: reference("session.ingress/v1"),
            reply_route_ref: None,
        },
        EventActor::default(),
    )
    .unwrap();
    event.branch_id = root.branch_id.clone();
    event.turn_id = Some(TurnId::new());
    event
}

fn request(root: &SessionEvent, events: Vec<SessionEvent>) -> AppendRequest {
    AppendRequest {
        stream_id: root.stream_id,
        expected_head: EventCursor {
            stream_id: root.stream_id,
            sequence: root.sequence,
        },
        idempotency_key: "test-append".into(),
        events,
        payloads: Vec::new(),
        erasure_reference_commitment: None,
    }
}

#[test]
fn a_failed_history_plan_does_not_publish_a_staged_close() {
    let root = origin();
    let index = rules::HistoryIndex::from_history(std::slice::from_ref(&root)).unwrap();
    let closed = SessionEvent::typed(
        root.stream_id,
        EventData::SessionClosed {
            reason_key: "test_close".into(),
        },
        EventActor::default(),
    )
    .unwrap();
    let turn = accepted(&root);
    // The close is valid, but the following turn must fail in the same plan.
    assert!(
        index
            .plan(&request(&root, vec![closed.clone(), turn.clone()]))
            .is_err()
    );
    assert!(index.get_event(&closed.event_id).is_none());
    assert!(index.plan(&request(&root, vec![turn])).is_ok());
}

#[test]
fn history_deltas_publish_only_the_committed_coordinates() {
    let root = origin();
    let mut index = rules::HistoryIndex::from_history(std::slice::from_ref(&root)).unwrap();
    let mut turn = accepted(&root);
    let proposed = turn.clone();
    let delta = index.plan(&request(&root, vec![turn.clone()])).unwrap();
    assert!(index.get_event(&turn.event_id).is_none());
    turn.sequence = 2;
    turn.committed_at = 10;
    index.commit(delta, std::slice::from_ref(&turn));
    assert_eq!(index.get_event(&turn.event_id), Some(&turn));
    assert!(index.plan(&request(&root, vec![turn])).is_err());
    assert!(index.plan(&request(&root, vec![proposed])).is_err());
}

#[test]
fn a_fork_excludes_ancestor_events_after_its_frozen_cursor() {
    let root = origin();
    let mut before = SessionEvent::typed(
        root.stream_id,
        EventData::SessionMetadataChanged {
            field: "title".into(),
            new_value_ref: reference("session.text/v1"),
        },
        EventActor::default(),
    )
    .unwrap();
    before.branch_id = root.branch_id.clone();
    before.sequence = 2;
    let mut fork = SessionEvent::typed(
        root.stream_id,
        EventData::BranchCreated {
            parent_branch_id: root.branch_id.clone().unwrap(),
            parent_cursor: EventCursor {
                stream_id: root.stream_id,
                sequence: 2,
            },
        },
        EventActor::default(),
    )
    .unwrap();
    fork.branch_id = Some(BranchId::new());
    fork.sequence = 3;
    let mut after = before.clone();
    after.event_id = EventId::new();
    after.sequence = 4;
    let history = [root, before, fork, after];
    let selected = lineage::frozen_lineage(
        history.iter(),
        &history[2].stream_id,
        history[2].branch_id.as_ref().unwrap(),
        4,
    )
    .unwrap();
    assert!(lineage::includes(&selected, &history[0]));
    assert!(lineage::includes(&selected, &history[1]));
    assert!(lineage::includes(&selected, &history[2]));
    assert!(!lineage::includes(&selected, &history[3]));
}

#[test]
fn an_observed_tool_start_prevents_automatic_turn_requeue() {
    let root = origin();
    let turn = accepted(&root);
    let turn_id = turn.turn_id.as_ref().unwrap();
    assert!(rules::can_requeue_turn([&turn], turn_id));
    let mut started = SessionEvent::typed(
        root.stream_id,
        EventData::ToolEffectStarted {
            policy_event_id: EventId::new(),
            confirmation_event_id: None,
            execution_ref: reference("session.tool-call/v1"),
        },
        EventActor::default(),
    )
    .unwrap();
    started.branch_id = root.branch_id.clone();
    started.turn_id = turn.turn_id.clone();
    started.invocation_id = Some(InvocationId::new());
    assert!(!rules::can_requeue_turn([&turn, &started], turn_id));
}
