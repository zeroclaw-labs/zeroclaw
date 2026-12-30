use super::*;
use crate::client::Transport;
use crate::keymap::{ModalAction, RebindableActions};
use ratatui::{Terminal, backend::TestBackend};
use serde_json::{Value, json};

const ANSWER: &str = "Retain the existing plan.\nDocument the decision.";

fn paused(request_id: &str) -> Value {
    json!({"response": {"kind": "status", "status": {
        "task_id": "goal-1", "status": "paused", "execution_epoch": 4,
        "accounting_state": "complete", "pause_reason": "needs_user_input",
        "resumable": true, "pending_input": {
            "request_id": request_id, "question": RECONNECT_QUESTION,
            "choices": ["Amend the plan.", ANSWER]
        }
    }}})
}

fn notify(chat: &Chat) {
    chat.rpc.push_notification_for_test(
        "session/goal_update",
        json!({"paused_for_blocker": {"session_id":"sess-1", "reason":"needs_user_input"}}),
    );
}

async fn status(chat: &mut Chat, rx: &mut mpsc::Receiver<String>, result: Value) {
    chat.tick_transport_events();
    let request = next_rpc_request(rx, "missing silent Goal status").await;
    assert_eq!(request["method"], method::SESSION_GOAL);
    assert_eq!(
        request["params"],
        json!({"command":"/goal status","session_id":"sess-1"})
    );
    respond_ok(&chat.rpc.rpc, &request, result);
    tokio::task::yield_now().await;
    chat.tick_transport_events();
}

fn render(chat: &mut Chat, height: u16) -> String {
    let mut term = Terminal::new(TestBackend::new(94, height)).unwrap();
    term.draw(|frame| chat.draw(frame, frame.area())).unwrap();
    overlay_text(&term, Rect::new(0, 0, 94, height))
}

async fn key(chat: &mut Chat, action: ModalAction) {
    let chord = action
        .resolved()
        .into_iter()
        .next()
        .expect("bound modal action");
    chat.handle_key(
        KeyEvent::new(chord.code, chord.modifiers),
        &mut headless_term(),
    )
    .await;
}

#[tokio::test]
async fn goal_input_indented_choice_shows_the_entire_answer_before_confirmation() {
    let (mut chat, mut rx) = test_chat();
    Arc::get_mut(&mut chat.rpc).unwrap().goal_input_selection = true;
    chat.phase = ChatPhase::Active(Box::new(state()));
    let answer = format!("Keep scope\n{}and authorize the amendment", " ".repeat(100));
    let mut reply = paused("indented");
    reply["response"]["status"]["pending_input"]["choices"][0] = json!(answer);
    status(&mut chat, &mut rx, reply).await;

    let rendered = render(&mut chat, 32);
    assert!(rendered.contains("Keep scope"), "{rendered}");
    assert!(
        rendered.contains("and authorize the amendment"),
        "{rendered}"
    );
    // Shrinking the viewport invalidates even a previously visible answer.
    render(&mut chat, 7);
    key(&mut chat, ModalAction::Confirm).await;
    tokio::task::yield_now().await;
    assert!(rx.try_recv().is_err());
    assert!(active_state(&mut chat).goal_selector().is_some());
    render(&mut chat, 32);
    key(&mut chat, ModalAction::Confirm).await;
    let resume = next_rpc_request(&mut rx, "full visible answer").await;
    assert_eq!(resume["method"], method::SESSION_GOAL);
    assert_eq!(
        resume["params"],
        json!({
            "session_id": "sess-1", "expected_request_id": "indented",
            "command": format!("/goal resume {answer}")
        })
    );
}

#[tokio::test]
async fn goal_input_free_form_question_is_literal_once_live_and_restored() {
    let question = "Use <button> or <input>?";
    for fence in ["~~~", "~~~~~"] {
        let reply = format!("{fence}ask_user\n❓ Your input is required:\n{question}\n{fence}");
        let (mut chat, mut rx) = test_chat();
        Arc::get_mut(&mut chat.rpc).unwrap().goal_input_selection = true;
        chat.phase = ChatPhase::Active(Box::new(state()));
        let tool = p5_tool(&chat, "ask_user");
        reconnect_chunk(&chat, &reply);
        reconnect_candidate(&chat, &reply);
        notify(&chat);
        let mut projection = paused("free-form");
        projection["response"]["status"]["pending_input"]["choices"] = json!([]);
        projection["response"]["status"]["pending_input"]["question"] = json!(question);
        status(&mut chat, &mut rx, projection).await;
        assert_eq!(active_state(&mut chat).entries()[0], tool);
        let live = render_reconnect_transcript(&mut chat);
        assert!(live.contains("tool: ask_user"), "{live}");
        assert_eq!(live.match_indices(question).count(), 1, "{live}");
        assert!(live.contains("/goal resume"), "{live}");
        assert!(!active_state(&mut chat).has_choice_overlay());

        let mut restored = state();
        restored.load_history(refresh_messages(&[("assistant", &reply)]), false);
        chat.phase = ChatPhase::Active(Box::new(restored));
        let history = render_reconnect_transcript(&mut chat);
        assert_eq!(history.match_indices(question).count(), 1, "{history}");
        assert!(!active_state(&mut chat).has_choice_overlay());
    }
}

#[tokio::test]
async fn goal_input_selection_uses_guarded_resume_once_on_both_native_transports() {
    for transport in [Transport::Local, Transport::Wss] {
        let (mut chat, mut rx) = test_chat_with_transport(transport);
        Arc::get_mut(&mut chat.rpc).unwrap().goal_input_selection = true;
        chat.phase = ChatPhase::Active(Box::new(state()));
        active_state(&mut chat)
            .input_bar
            .insert_text("existing draft");
        let tool = p5_tool(&chat, "ask_user");
        reconnect_chunk(&chat, RECONNECT_QUESTION);
        reconnect_candidate(&chat, RECONNECT_QUESTION);
        chat.drain_notifications();
        assert!(!active_state(&mut chat).has_choice_overlay());
        notify(&chat);
        notify(&chat);
        status(&mut chat, &mut rx, paused("first")).await;
        assert_eq!(
            active_state(&mut chat).entries(),
            &[
                tool,
                ChatEntry::AgentMessage(RECONNECT_QUESTION.into()),
                ChatEntry::SystemMessage(crate::i18n::t("zc-goal-paused-input").into()),
            ]
        );
        let rendered = render(&mut chat, 32);
        assert!(
            rendered.contains("Choose an answer to resume"),
            "{rendered}"
        );
        assert!(rendered.contains("Amend the plan."));
        assert!(rendered.contains("Document the decision."));
        assert!(active_state(&mut chat).pending_elicitation().is_none());

        key(&mut chat, ModalAction::Down).await;
        notify(&chat);
        status(&mut chat, &mut rx, paused("first")).await;
        assert_eq!(active_state(&mut chat).goal_selector().unwrap().cursor, 1);
        render(&mut chat, 7);
        key(&mut chat, ModalAction::Confirm).await;
        assert!(active_state(&mut chat).goal_selector().is_some());
        render(&mut chat, 32);
        key(&mut chat, ModalAction::Confirm).await;
        key(&mut chat, ModalAction::Confirm).await;
        assert!(!active_state(&mut chat).turn_in_flight);
        let resume = next_rpc_request(&mut rx, "answer must use session/goal").await;
        assert_eq!(resume["method"], method::SESSION_GOAL);
        assert_eq!(
            resume["params"],
            json!({
                "session_id":"sess-1", "expected_request_id":"first",
                "command":format!("/goal resume {ANSWER}")
            })
        );
        assert!(active_state(&mut chat).goal_selector().is_none());
        assert!(rx.try_recv().is_err());
        respond_ok(
            &chat.rpc.rpc,
            &resume,
            json!({"response":{"kind":"queued", "status":"resume"}}),
        );
        tokio::task::yield_now().await;
        notify(&chat);
        status(&mut chat, &mut rx, paused("first")).await;
        assert!(active_state(&mut chat).goal_selector().is_none());
        chat.rpc.push_notification_for_test(
            "session/goal_update",
            json!({"command_failed":{"session_id":"sess-1"}}),
        );
        tokio::task::yield_now().await;
        status(&mut chat, &mut rx, paused("new")).await;
        assert_eq!(
            active_state(&mut chat)
                .goal_selector()
                .unwrap()
                .input
                .request_id,
            "new"
        );
    }
}

#[tokio::test]
async fn goal_input_reattach_restores_without_elicitation_and_dismissal_is_local() {
    for path in [
        GoalReconnectPath::StartResume,
        GoalReconnectPath::AttachEntry,
    ] {
        let (mut chat, mut rx, _) = goal_reconnect_chat(path, true).await;
        Arc::get_mut(&mut chat.rpc).unwrap().goal_input_selection = true;
        // A resumed workspace also polls its Git branch on the first tick.
        // Settle that independent request before checking Escape is silent.
        chat.maybe_refresh_git_branch();
        let branch = next_rpc_request(&mut rx, "resumed workspace branch").await;
        assert_eq!(branch["method"], method::SESSION_GIT_BRANCH);
        assert_eq!(branch["params"]["session_id"], "sess-1");
        respond_ok(&chat.rpc.rpc, &branch, json!({"branch":null,"hash":null}));
        let before = active_state(&mut chat).entries().to_vec();
        status(&mut chat, &mut rx, paused("first")).await;
        assert_eq!(active_state(&mut chat).entries(), before.as_slice());
        assert!(active_state(&mut chat).goal_selector().is_some());
        key(&mut chat, ModalAction::Cancel).await;
        chat.tick_transport_events();
        tokio::task::yield_now().await;
        assert!(rx.try_recv().is_err());
        notify(&chat);
        status(&mut chat, &mut rx, paused("first")).await;
        assert!(active_state(&mut chat).goal_selector().is_none());
        notify(&chat);
        status(&mut chat, &mut rx, paused("second")).await;
        assert!(active_state(&mut chat).goal_selector().is_some());
        key(&mut chat, ModalAction::Cancel).await;
        active_state(&mut chat)
            .input_bar
            .insert_text("/goal resume a different answer");
        key(&mut chat, ModalAction::Confirm).await;
        let resume = next_rpc_request(&mut rx, "manual answer").await;
        assert_eq!(
            resume["params"],
            json!({"session_id":"sess-1", "command":"/goal resume a different answer"})
        );
    }
}

#[tokio::test]
async fn goal_input_rejects_obsolete_status_and_unsafe_or_noninteractive_choices() {
    let (mut chat, mut rx) = test_chat();
    chat.phase = ChatPhase::Active(Box::new(state()));
    notify(&chat);
    chat.tick_transport_events();
    assert!(rx.try_recv().is_err());
    assert!(
        chat.rpc
            .session_goal("sess-1", "/goal resume x", Some("stale"))
            .await
            .is_err()
    );
    assert!(rx.try_recv().is_err());
    Arc::get_mut(&mut chat.rpc).unwrap().goal_input_selection = true;
    chat.tick_transport_events();
    let old = next_rpc_request(&mut rx, "initial activation").await;
    for choices in [
        json!([]),
        json!(["bad\u{001b}"]),
        json!(["\u{202e}misleading"]),
        json!(["", "okay"]),
    ] {
        notify(&chat);
        let mut result = paused("first");
        result["response"]["status"]["pending_input"]["choices"] = choices;
        status(&mut chat, &mut rx, result).await;
        assert!(active_state(&mut chat).goal_selector().is_none());
    }
    notify(&chat);
    status(&mut chat, &mut rx, paused("new")).await;
    respond_ok(&chat.rpc.rpc, &old, paused("obsolete"));
    tokio::task::yield_now().await;
    chat.tick_transport_events();
    assert_eq!(
        active_state(&mut chat)
            .goal_selector()
            .unwrap()
            .input
            .request_id,
        "new"
    );
    notify(&chat);
    chat.tick_transport_events();
    let pending = next_rpc_request(&mut rx, "newer status").await;
    active_state(&mut chat).reset_for_session("sess-2".into(), None, Default::default());
    respond_ok(&chat.rpc.rpc, &pending, paused("obsolete"));
    tokio::task::yield_now().await;
    chat.tick_transport_events();
    assert!(active_state(&mut chat).goal_selector().is_none());
}
