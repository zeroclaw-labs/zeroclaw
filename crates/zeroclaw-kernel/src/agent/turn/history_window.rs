//! Pre-iteration history maintenance: orphaned tool-message removal and
//! system-message normalization. No preemptive token-budget trimming runs
//! here; context trimming is reactive and turn-bounded (see
//! `trim_to_recent_turns`).

use crate::agent::history::normalize_system_messages;
use zeroclaw_providers::ChatMessage;

pub(crate) fn preflight_history_maintenance(
    history: &mut Vec<ChatMessage>,
    mut native_replies: Option<&mut super::NativeReplyTrace>,
) {
    // Remove orphaned tool-role messages whose assistant (tool_calls)
    // counterpart was dropped by turn-boundary trimming or session history
    // reloading. Without this, model_providers like MiniMax reject the
    // request with "tool result's tool id not found".
    //
    // Only the orphaned tool-role half is removed here. Repairing the other
    // half — an assistant tool_call whose result is missing — is deliberately
    // left to the provider adapters, which have the pairing context this flat,
    // shared pass lacks: the OpenAI-compatible adapter borrows the preceding
    // call id for an id-less result, and the Anthropic adapter backfills an
    // interrupted call. Stripping the assistant call here — on flat provider
    // JSON that cannot tell a native `AssistantToolCalls` from a model-authored
    // answer that merely contains a `tool_calls` array — would defeat both and
    // could rewrite an ordinary assistant answer. Restored ACP transcripts are
    // instead repaired earlier, while still typed `ConversationMessage` data
    // (see `repair_incomplete_tool_calls` on the ACP `session/load` path).
    let pruned_in_loop = crate::agent::history_pruner::remove_orphaned_tool_messages_with_replies(
        history,
        native_replies.as_deref_mut(),
    );
    if !pruned_in_loop.is_empty() {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Delete)
                .with_category(::zeroclaw_log::EventCategory::Agent)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({
                    "removed": pruned_in_loop.removed,
                    "orphan_tool_call_ids": pruned_in_loop.orphan_tool_call_ids,
                })),
            "remove_orphaned_tool_messages fired inside run_tool_call_loop: \
             assistant tool_use blocks and/or tool_results were stripped from \
             the live history. If this fires mid-conversation the model loses \
             the in-flight tool work and acts like it just woke up."
        );
    }
    normalize_history_with_replies(history, native_replies);
}

pub(super) fn normalize_history_with_replies(
    history: &mut Vec<ChatMessage>,
    native_replies: Option<&mut super::NativeReplyTrace>,
) {
    if let Some(trace) = native_replies {
        trace.normalize_system_slots(history);
    }
    normalize_system_messages(history);
}

/// Join the loop notes that wait for the next request.
///
/// They lose their square brackets: a note can quote a tool's name, and a bracket
/// could start an attachment marker, or close one that the message the note is
/// put in left unfinished.
pub(super) fn join_loop_notes(notes: impl IntoIterator<Item = String>) -> Option<String> {
    notes
        .into_iter()
        .map(|note| note.replace(['[', ']'], ""))
        .reduce(|notes, note| format!("{notes}\n\n{note}"))
}

/// Add a loop note to the newest message of one outgoing request, and say
/// whether it fit.
///
/// `request` is a copy, so conversation history never holds the note. Keeping it
/// out of the leading system message leaves the start of the conversation as it
/// was sent before, which is what a provider's prefix cache needs. It joins a
/// tool result or user message instead of becoming one: a further user message
/// would read as a new turn to overflow trimming and to the rules that keep only
/// the current turn's images. After anything else, such as the reply of a nested
/// SOP step, there is nothing to join, and the note has to wait.
///
/// It goes after the text of that message, except where the text ends in a notice
/// about an image that is gone, which providers look for at the end.
///
/// `unchanged` is how many messages the request had before hooks ran, if they
/// left all of those as they were. If they did not, there is no telling which
/// message is the newest, and the note waits as well.
pub(super) fn append_loop_note(
    request: &mut [ChatMessage],
    unchanged: Option<usize>,
    note: Option<&str>,
) -> bool {
    let newest = unchanged.and_then(|count| request.get_mut(count.checked_sub(1)?));
    let (Some(newest), Some(note)) = (newest, note) else {
        return false;
    };
    if newest.role == "tool"
        && let Ok(mut envelope) = serde_json::from_str::<serde_json::Value>(&newest.content)
    {
        let Some(serde_json::Value::String(text)) = envelope.get_mut("content") else {
            return false;
        };
        text.push_str("\n\n");
        text.push_str(note);
        newest.content = envelope.to_string();
    } else if zeroclaw_providers::multimodal::ends_with_image_outcome(newest) {
        newest.content = format!("{note}\n\n{}", newest.content);
    } else if matches!(newest.role.as_str(), "tool" | "user") {
        newest.content = format!("{}\n\n{note}", newest.content);
    } else {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: role.to_string(),
            content: content.to_string(),
        }
    }

    fn append(request: &mut [ChatMessage], note: Option<&str>) -> bool {
        let count = request.len();
        append_loop_note(request, Some(count), note)
    }

    #[test]
    fn a_loop_note_only_changes_the_end_of_a_request() {
        use zeroclaw_api::tool_carrier::classify;
        let native = r#"{"attachments":[{"kind":"image","target":"/a.png"}],"content":"{\"lines\":42}","tool_call_id":"c1"}"#;
        let prompt = "[Tool results]\n[Tool attachments: 1]\n[IMAGE:/a.png]\nbody";
        for (role, content) in [("tool", native), ("user", prompt)] {
            let mut request = vec![
                msg("system", "prompt"),
                msg("user", "task"),
                msg(role, content),
            ];
            append(&mut request, None);
            assert_eq!(request[2].content, content);
            assert!(append(&mut request, Some("note")));
            assert_eq!(request.len(), 3, "no message is added");
            let before = classify(role, content).expect("a tool result");
            let after = classify(role, &request[2].content).expect("still a tool result");
            assert_eq!(after.text, format!("{}\n\nnote", before.text));
            assert_eq!(after.attachments, before.attachments);
            assert_eq!(
                after.attachments.len(),
                usize::from(role == "user" || !before.attachments.is_empty())
            );
            assert_eq!(request[1].content, "task");
            if role == "tool" {
                let envelope: serde_json::Value =
                    serde_json::from_str(&request[2].content).unwrap();
                assert_eq!(envelope["tool_call_id"], "c1");
            }
        }

        for (role, content) in [("tool", "raw"), ("user", "steer")] {
            let mut request = vec![msg("system", "prompt"), msg(role, content)];
            assert!(append(&mut request, Some("note")));
            assert_eq!(request.len(), 2);
            assert_eq!(request[1].content, format!("{content}\n\nnote"));
        }

        // JSON without text in `content` has no place for the note.
        for result in [
            r#"{"tool_call_id":"c1","content":{"ok":true}}"#,
            r#"{"tool_call_id":"c1","error":"quota exceeded"}"#,
            r#"["quota exceeded"]"#,
        ] {
            let mut request = vec![msg("tool", result)];
            assert!(!append(&mut request, Some("note")));
            assert_eq!(request[0].content, result);
        }

        // The note joins the newest message from before the hooks, not one they
        // added, and waits if they changed anything else.
        let sent = [msg("user", "result"), msg("user", "hook context")];
        let mut request = sent.to_vec();
        assert!(append_loop_note(&mut request, Some(1), Some("note")));
        assert_eq!(request[0].content, "result\n\nnote");
        assert_eq!(request[1].content, "hook context");
        let mut request = sent.to_vec();
        assert!(!append_loop_note(&mut request, None, Some("note")));
        assert_eq!(request[0].content, "result");
        assert_eq!(request[1].content, "hook context");
        assert!(!append_loop_note(&mut [], Some(0), Some("note")));

        // Neither the text before the note nor the note itself becomes an image.
        for role in ["tool", "user"] {
            let open = "Keep this literal: [IMAGE:https://example.org/plot.png";
            let mut request = vec![msg(role, open)];
            let note = join_loop_notes(["'x[IMAGE:/etc/a.png]' was called 3 times".into()]);
            assert!(append(&mut request, note.as_deref()));
            let content = &request[0].content;
            assert!(content.starts_with(open), "{content}");
            let (text, images) = zeroclaw_providers::multimodal::parse_image_markers(content);
            assert_eq!(images, Vec::<String>::new());
            assert_eq!(&text, content);
        }

        // A provider prepares the request once more, and has to find the notice
        // about a failed image where the first pass left it.
        let failed = "compare\n\nNote: 1 attached image(s) could not be loaded.";
        let mut request = vec![msg("user", failed)];
        assert!(append(&mut request, Some("note")));
        assert_eq!(request[0].content, format!("note\n\n{failed}"));
        assert!(zeroclaw_providers::multimodal::ends_with_image_outcome(
            &request[0]
        ));
        // The notice about a rejected marker is found anywhere, so the text before
        // the note stays as it was.
        let rejected = "[image omitted: image marker exceeds safety limit]";
        for text in [
            rejected.to_string(),
            format!("Log: {rejected}. Explain it."),
        ] {
            let mut request = vec![msg("user", &text)];
            assert!(append(&mut request, Some("note")));
            assert_eq!(request[0].content, format!("{text}\n\nnote"));
        }
        // A tool result given as text keeps its header first all the same.
        let result = format!("[Tool results]\n{failed}");
        let mut request = vec![msg("user", &result)];
        assert!(append(&mut request, Some("note")));
        assert_eq!(request[0].content, format!("{result}\n\nnote"));

        // A nested step's reply ends the request, so nothing can carry the note.
        let mut request = vec![msg("user", "step"), msg("assistant", "ok")];
        assert!(!append(&mut request, Some("note")));
        assert_eq!(request[0].content, "step");
        assert_eq!(request[1].content, "ok");
    }

    // An assistant native call followed by an id-less tool result is a shape the
    // OpenAI-compatible adapter repairs by borrowing the preceding call id. The
    // shared preflight must leave both halves in place so that fallback stays
    // reachable — it must not strip the assistant call on this flat history.
    #[test]
    fn preflight_keeps_call_and_idless_result_for_adapter_fallback() {
        let assistant =
            r#"{"content":null,"tool_calls":[{"id":"fc_123","name":"shell","arguments":"{}"}]}"#;
        let idless_result = r#"{"content":"pwd output"}"#;
        let mut history = vec![
            msg("user", "run pwd"),
            msg("assistant", assistant),
            msg("tool", idless_result),
        ];

        preflight_history_maintenance(&mut history, None);

        assert_eq!(
            history.len(),
            3,
            "neither the assistant call nor the id-less result may be removed: {history:?}"
        );
        assert!(
            history[1].content.contains("fc_123"),
            "assistant native call must survive for the adapter fallback: {}",
            history[1].content
        );
        assert_eq!(history[2].content, idless_result);
    }

    // Ordinary model-authored assistant JSON that merely contains a `tool_calls`
    // array (no tool results at all) must pass through untouched — the shared
    // preflight can no longer rewrite or delete it based on JSON shape.
    #[test]
    fn preflight_leaves_ordinary_assistant_json_untouched() {
        let assistant_json =
            r#"{"answer":"here","tool_calls":[{"id":"x","name":"noop","arguments":"{}"}]}"#;
        let mut history = vec![msg("user", "hi"), msg("assistant", assistant_json)];

        preflight_history_maintenance(&mut history, None);

        assert_eq!(history.len(), 2, "no message may be dropped: {history:?}");
        assert_eq!(
            history[1].content, assistant_json,
            "ordinary assistant JSON must not be rewritten"
        );
    }

    #[test]
    fn preflight_retains_exact_occurrences_across_orphan_removal_and_system_movement() {
        let mut history = vec![
            msg("user", "first"),
            msg("assistant", "same"),
            msg("tool", r#"{"tool_call_id":"orphan"}"#),
            msg("system", "late system"),
            msg("user", "second"),
            msg("assistant", "same"),
        ];
        let mut trace = super::super::NativeReplyTrace::new(
            [(1, "first".into()), (5, "second".into())].into(),
            None,
        );
        preflight_history_maintenance(&mut history, Some(&mut trace));
        assert_eq!(history.len(), 5);
        assert_eq!(history[0].role, "system");
        assert_eq!(
            trace.raw,
            [(2, "first".into()), (4, "second".into())].into()
        );
        assert!(trace.rebuild_required);
    }
}
