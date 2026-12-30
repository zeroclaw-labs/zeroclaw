//! Real IPC and WSS dispatch against a deterministic native ask_user worker.

use super::*;

const CHOICE: &str = "  Choose A.\nKeep line two.  ";

pub(super) struct InputResponses;

impl Respond for InputResponses {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(
            body["model"], "goal-worker",
            "input must bypass verification"
        );
        assert_ne!(body["stream"], true);
        let args = json!({"question": QUESTION, "choices": [CHOICE, "Choose B."]});
        let call = json!({"id":"ask","type":"function",
            "function":{"name":"ask_user","arguments":args.to_string()}});
        ResponseTemplate::new(200).set_body_json(json!({
            "choices":[{"message":{"role":"assistant","content":null,"tool_calls":[call]},"finish_reason":"tool_calls"}],
            "usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}
        }))
    }
}

async fn command(transport: &mut GoalTestTransport, id: u64, params: Value) -> GoalResponse {
    transport.send("session/goal", params, id).await;
    let reply = transport.receive().await;
    assert_eq!(reply["id"], id, "{reply}");
    assert!(reply["error"].is_null(), "{reply}");
    serde_json::from_value::<SessionGoalResult>(reply["result"].clone())
        .unwrap()
        .response
}

async fn await_input(
    fixture: &ActiveGoalFixture,
    transport: &mut GoalTestTransport,
    calls: usize,
) -> String {
    let mut candidate = None;
    let mut saw_call = false;
    let mut saw_result = false;
    let mut chunks = String::new();
    loop {
        let frame = transport.receive().await;
        match frame["method"].as_str() {
            Some("session/update") => {
                let update: SessionUpdateEvent =
                    serde_json::from_value(frame["params"].clone()).unwrap();
                match update {
                    SessionUpdateEvent::AgentMessageChunk { text, .. } => chunks.push_str(&text),
                    SessionUpdateEvent::ToolCall {
                        name, raw_input, ..
                    } => {
                        assert_eq!(name, "ask_user");
                        assert_eq!(raw_input, json!({}));
                        saw_call = true;
                    }
                    SessionUpdateEvent::ToolResult { name, .. } => {
                        assert!(saw_call);
                        assert_eq!(name, "ask_user");
                        saw_result = true;
                    }
                    _ => {}
                }
            }
            Some("session/goal_update") => {
                let update: SessionGoalUpdate =
                    serde_json::from_value(frame["params"].clone()).unwrap();
                match update {
                    SessionGoalUpdate::VerifiedCandidate {
                        candidate: text, ..
                    } => {
                        assert!(saw_result);
                        assert!(text.starts_with("~~~ask_user\n"));
                        assert!(text.ends_with("\n~~~"));
                        assert!(text.contains(&format!("{QUESTION}\n\n1. {CHOICE}\n2. Choose B.")));
                        assert!(candidate.replace(text).is_none());
                    }
                    SessionGoalUpdate::PausedForBlocker {
                        reason: Some(GoalPauseReasonWire::NeedsUserInput),
                        ..
                    } => break,
                    other => panic!("unexpected lifecycle update: {other:?}"),
                }
            }
            _ => panic!("unexpected frame: {frame}"),
        }
    }
    let rows = fixture.backend.load(&format!("rpc_{SESSION_ID}"));
    let last = rows.last().unwrap();
    assert_eq!(last.role, "assistant");
    assert_eq!(last.content, candidate.unwrap());
    assert_eq!(last.content, chunks);
    assert_eq!(
        fixture.server.received_requests().await.unwrap().len(),
        calls
    );
    let key = zeroclaw_goal::GoalSessionKey::zero_code(SESSION_ID)
        .unwrap()
        .durable_id();
    let supervisor = fixture
        .context
        .goal_runtime
        .supervisor(SESSION_ID)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !supervisor.worker_completed_for_session(&key).await {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let status = command(
        transport,
        10,
        json!({"session_id":SESSION_ID, "command":"/goal status"}),
    )
    .await;
    let GoalResponse::Status(status) = status else {
        panic!("expected status: {status:?}");
    };
    assert_eq!(status.status, GoalTaskStatusWire::Paused);
    assert_eq!(status.usage_totals.unwrap().total_tokens, 12 * calls as u64);
    let input = status.pending_input.unwrap();
    assert_eq!(input.question, QUESTION);
    assert_eq!(input.choices, [CHOICE, "Choose B."]);
    assert!(!input.request_id.is_empty());
    input.request_id
}

pub(super) async fn assert_input_selection(
    fixture: &ActiveGoalFixture,
    transport: &mut GoalTestTransport,
    remote: bool,
) {
    let signature = fixture.context.tui_registry.sign(TUI_ID).unwrap();
    transport
        .send(
            "initialize",
            json!({
                "protocol_version":1, "tui_id":TUI_ID, "tui_sig":signature,
                "auth_token":remote.then_some("zc_goal_test"),
                "clientCapabilities":{"goalInputSelection":{}}
            }),
            1,
        )
        .await;
    let initialized = transport.receive().await;
    assert_eq!(
        initialized["result"]["goalInputSelection"],
        json!({}),
        "{initialized}"
    );
    let started = command(
        transport,
        2,
        json!({"session_id":SESSION_ID,"command":format!("/goal start --unlimited {OBJECTIVE}")}),
    )
    .await;
    assert!(matches!(started, GoalResponse::Started(_)));
    let request_id = await_input(fixture, transport, 1).await;
    transport
        .send(
            "session/goal",
            json!([SESSION_ID, "/goal resume Choose B.", null]),
            3,
        )
        .await;
    let rejected = transport.receive().await;
    assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
    for (text, guard) in [
        ("/goal cancel", json!(request_id)),
        ("/goal resume", json!(request_id)),
        ("/goal resume Choose B.", Value::Null),
        ("/goal resume Choose B.", json!(" ")),
    ] {
        transport
            .send(
                "session/goal",
                json!({"session_id":SESSION_ID,"command":text,"expected_request_id":guard}),
                3,
            )
            .await;
        let rejected = transport.receive().await;
        assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
    }
    let selection = json!({"session_id":SESSION_ID, "command":format!("/goal resume {CHOICE}"), "expected_request_id":request_id});
    let mut tampered = selection.clone();
    tampered["command"] = json!("/goal resume Not offered");
    assert!(matches!(
        command(transport, 4, tampered).await,
        GoalResponse::Stale
    ));
    assert!(matches!(
        command(transport, 5, selection.clone()).await,
        GoalResponse::Resumed(_)
    ));
    // The next turn asks the identical question. Replaying a previous click
    // must not answer it, even though the literal answer still matches.
    assert_ne!(await_input(fixture, transport, 2).await, request_id);
    assert!(matches!(
        command(transport, 6, selection).await,
        GoalResponse::Stale
    ));
    let rows = fixture.backend.load(&format!("rpc_{SESSION_ID}"));
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(rows[1].role, "user");
    assert_eq!(rows[1].content, CHOICE);
    assert_eq!(fixture.server.received_requests().await.unwrap().len(), 2);
}
