//! Pre-iteration history maintenance: orphaned tool-message removal and
//! system-message normalization. No preemptive token-budget trimming runs
//! here; context trimming is reactive and turn-bounded (see
//! `trim_to_recent_turns`).

use crate::agent::history::normalize_system_messages;
use zeroclaw_providers::ChatMessage;

pub(crate) fn preflight_history_maintenance(history: &mut Vec<ChatMessage>) {
    // Remove orphaned tool-role messages whose assistant (tool_calls)
    // counterpart was dropped by turn-boundary trimming or session history
    // reloading. Without this, model_providers like MiniMax reject the
    // request with "tool result's tool id not found".
    //
    // Missing results are resolved by the provider adapters, which own the
    // wire protocol's interrupted-result behavior. This pass only removes
    // unpaired result messages using explicit call identity.
    let pruned_in_loop = crate::agent::history_pruner::remove_orphaned_tool_messages(history);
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
    normalize_system_messages(history);
}

/// Return whether a hook kept the original message rows in place.
///
/// Hook implementations may rewrite visible content (for example, to cap a
/// tool result) while retaining the same message identity. Those edits are
/// safe for transient request annotations and suffix extraction. Insertions,
/// removals, reordering, or changes to typed tool identity are structural and
/// must still be treated as an unsafe mutation.
pub(super) fn preserves_message_prefix(request: &[ChatMessage], original: &[ChatMessage]) -> bool {
    request.len() >= original.len()
        && request.iter().zip(original).all(|(current, before)| {
            current.role == before.role
                // Tool-result caps may rewrite only the visible result body;
                // user/system/assistant rewrites can change the note's turn
                // boundary and therefore remain structural.
                && (current.content == before.content || current.role == "tool")
                && current.timestamp == before.timestamp
                && current.attachments == before.attachments
                && current.reasoning_content == before.reasoning_content
                && current.tool_calls.len() == before.tool_calls.len()
                && current
                    .tool_calls
                    .iter()
                    .zip(&before.tool_calls)
                    .all(|(left, right)| {
                        left.id == right.id
                            && left.name == right.name
                            && left.arguments == right.arguments
                            && left.extra_content == right.extra_content
                    })
                && match (&current.tool_result, &before.tool_result) {
                    (None, None) => true,
                    (Some(left), Some(right)) => {
                        left.tool_call_id == right.tool_call_id
                            && left.tool_name == right.tool_name
                            && left.success == right.success
                            && left.session_prompt_tool_result == right.session_prompt_tool_result
                    }
                    _ => false,
                }
        })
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
    if zeroclaw_providers::multimodal::ends_with_image_outcome(newest) {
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
            timestamp: None,
            tool_calls: Vec::new(),
            tool_result: None,
            reasoning_content: None,
            role: role.to_string(),
            content: content.to_string(),

            attachments: Vec::new(),
        }
    }

    fn append(request: &mut [ChatMessage], note: Option<&str>) -> bool {
        let count = request.len();
        append_loop_note(request, Some(count), note)
    }

    #[test]
    fn a_loop_note_only_changes_the_end_of_a_request() {
        let native = ChatMessage::tool_result(zeroclaw_providers::ToolResultMessage {
            tool_call_id: "c1".into(),
            tool_name: "shell".into(),
            content: "body".into(),
            success: Some(true),
            attachments: vec![zeroclaw_api::media::AttachmentReference {
                target: "/a.png".into(),
                kind: zeroclaw_api::media::AttachmentKind::Image,
            }],
            session_prompt_tool_result: false,
        });
        for mut request in [
            vec![msg("system", "prompt"), msg("user", "task"), native],
            vec![
                msg("system", "prompt"),
                msg("user", "task"),
                msg("user", "body"),
            ],
        ] {
            let original = request[2].clone();
            append(&mut request, None);
            assert_eq!(request[2].content, original.content);
            assert!(append(&mut request, Some("note")));
            assert_eq!(request.len(), 3, "no message is added");
            assert_eq!(request[2].content, "body\n\nnote");
            assert_eq!(request[2].attachments, original.attachments);
            assert_eq!(request[1].content, "task");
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
        let idless_result = "pwd output";
        let mut history = vec![
            msg("user", "run pwd"),
            ChatMessage::assistant_tool_calls(
                String::new(),
                vec![zeroclaw_api::model_provider::ToolCall {
                    id: "fc_123".into(),
                    name: "shell".into(),
                    arguments: "{}".into(),
                    extra_content: None,
                }],
                None,
            ),
            msg("tool", idless_result),
        ];

        preflight_history_maintenance(&mut history);

        assert_eq!(
            history.len(),
            3,
            "neither the assistant call nor the id-less result may be removed: {history:?}"
        );
        assert!(
            history[1].tool_calls.iter().any(|call| call.id == "fc_123"),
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
        let mut history = vec![msg("user", "hi"), ChatMessage::assistant(assistant_json)];

        preflight_history_maintenance(&mut history);

        assert_eq!(history.len(), 2, "no message may be dropped: {history:?}");
        assert_eq!(
            history[1].content, assistant_json,
            "ordinary assistant JSON must not be rewritten"
        );
    }
}
