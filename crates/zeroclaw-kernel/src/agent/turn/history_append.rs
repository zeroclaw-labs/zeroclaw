//! History append for one tool round: the assistant message plus per-call
//! `role=tool` messages (native) or a `[Tool results]` user message (prompt
//! mode).
//!
//! Attachments ride the carrier grammar from `zeroclaw_api::tool_carrier` at
//! a fixed position the parsers reach without scanning body text: a sibling
//! `attachments` array in each native envelope (always present, `[]` for
//! none) and a `[Tool attachments: N]` count line plus N marker lines in the
//! prompt-mode carrier (N aggregated across the round's tools).

use zeroclaw_providers::{ChatMessage, ToolCall, ToolResultMessage};

use super::results_collect::ToolRoundResult;
pub(crate) trait AssistantHistoryInput {
    fn into_assistant_history(self) -> ChatMessage;
}

impl AssistantHistoryInput for ChatMessage {
    fn into_assistant_history(self) -> ChatMessage {
        self
    }
}

impl AssistantHistoryInput for String {
    fn into_assistant_history(self) -> ChatMessage {
        ChatMessage::assistant(self)
    }
}

pub(crate) fn append_tool_round_to_history(
    history: &mut Vec<ChatMessage>,
    assistant_history: impl AssistantHistoryInput,
    native_tool_calls: &[ToolCall],
    individual_results: &[ToolRoundResult],
    _tool_results: &str,
    _use_native_tools: bool,
) {
    history.push(assistant_history.into_assistant_history());
    if native_tool_calls.is_empty() {
        for result in individual_results {
            history.push(native_result_message(
                result,
                result.tool_call_id.as_deref(),
            ));
        }
    } else {
        // `zip` would drop trailing results on any length divergence,
        // leaving a native tool_use id with no matching tool_result.
        // Pair on each result's own id instead.
        for (idx, result) in individual_results.iter().enumerate() {
            let resolved_id = result
                .tool_call_id
                .as_deref()
                .or_else(|| native_tool_calls.get(idx).map(|call| call.id.as_str()));
            history.push(native_result_message(result, resolved_id));
        }
    }
}

fn native_result_message(result: &ToolRoundResult, tool_call_id: Option<&str>) -> ChatMessage {
    ChatMessage::tool_result(ToolResultMessage {
        tool_call_id: tool_call_id.unwrap_or_default().to_string(),
        tool_name: result.tool_name.clone(),
        content: result.output.clone(),
        success: Some(result.success),
        session_prompt_tool_result: result.sensitive_session_prompt,
        attachments: result.attachments.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::ToolRoundResult;
    use super::append_tool_round_to_history;
    use crate::agent::prompt::redact_session_prompt_tool_exchanges_for_export;
    use zeroclaw_api::media::{AttachmentKind, AttachmentReference};
    use zeroclaw_providers::{ChatMessage, ToolCall};

    fn result(
        id: Option<&str>,
        name: &str,
        body: &str,
        success: bool,
        attachments: Vec<AttachmentReference>,
        sensitive: bool,
    ) -> ToolRoundResult {
        ToolRoundResult {
            success,
            tool_name: name.into(),
            tool_call_id: id.map(str::to_owned),
            output: body.into(),
            sensitive_session_prompt: sensitive,
            attachments,
        }
    }

    #[test]
    fn typed_round_preserves_assistant_calls_and_result_identity() {
        let calls = vec![ToolCall {
            id: "call-1".into(),
            name: "shell".into(),
            arguments: r#"{"command":"pwd"}"#.into(),
            extra_content: None,
        }];
        let mut history = Vec::new();
        let assistant =
            ChatMessage::assistant_tool_calls("checking", calls.clone(), Some("thinking".into()));
        append_tool_round_to_history(
            &mut history,
            assistant,
            &calls,
            &[result(
                Some("call-1"),
                "shell",
                "workspace",
                true,
                Vec::new(),
                false,
            )],
            "unused",
            true,
        );

        assert_eq!(history.len(), 2);
        assert_eq!(history[0].tool_calls.len(), calls.len());
        assert_eq!(history[0].tool_calls[0].id, calls[0].id);
        assert_eq!(history[0].tool_calls[0].name, calls[0].name);
        assert_eq!(history[0].tool_calls[0].arguments, calls[0].arguments);
        assert_eq!(history[0].reasoning_content.as_deref(), Some("thinking"));
        assert_eq!(history[1].role, "tool");
        let metadata = history[1]
            .tool_result
            .as_ref()
            .expect("typed result metadata");
        assert_eq!(metadata.tool_call_id, "call-1");
        assert_eq!(metadata.tool_name, "shell");
        assert_eq!(metadata.success, Some(true));
        assert_eq!(history[1].content, "workspace");
    }

    #[test]
    fn typed_session_prompt_result_is_redacted_without_mutating_working_history() {
        let calls = vec![ToolCall {
            id: "private-call".into(),
            name: "session_prompt_set".into(),
            arguments: r#"{"content":"private"}"#.into(),
            extra_content: None,
        }];
        let attachment = AttachmentReference {
            kind: AttachmentKind::Image,
            target: "/tmp/private.png".into(),
        };
        let mut history = Vec::new();
        append_tool_round_to_history(
            &mut history,
            ChatMessage::assistant_tool_calls("", calls.clone(), None),
            &calls,
            &[result(
                Some("private-call"),
                "session_prompt_set",
                "private body",
                true,
                vec![attachment],
                true,
            )],
            "unused",
            true,
        );

        assert_eq!(history[1].content, "private body");
        let exported = redact_session_prompt_tool_exchanges_for_export(&history);
        assert_eq!(
            exported[0].content,
            "[Session-prompt tool exchange omitted from export]"
        );
        assert!(exported[0].tool_calls.is_empty());
        assert_eq!(
            exported[1].content,
            "[Session-prompt tool exchange omitted from export]"
        );
        assert!(exported[1].attachments.is_empty());
    }

    #[test]
    fn ordinary_typed_results_keep_content_and_attachments() {
        let attachment = AttachmentReference {
            kind: AttachmentKind::Document,
            target: "/tmp/result.txt".into(),
        };
        let mut history = Vec::new();
        append_tool_round_to_history(
            &mut history,
            "assistant text".to_string(),
            &[],
            &[result(
                None,
                "read",
                "plain output",
                true,
                vec![attachment.clone()],
                false,
            )],
            "unused",
            false,
        );

        assert_eq!(history[1].role, "tool");
        assert_eq!(history[1].content, "plain output");
        assert_eq!(history[1].attachments, vec![attachment]);
        assert!(history[1].tool_result.is_some());
    }

    #[test]
    fn missing_result_id_uses_native_call_id() {
        let calls = vec![ToolCall {
            id: "native-id".into(),
            name: "shell".into(),
            arguments: "{}".into(),
            extra_content: None,
        }];
        let mut history = Vec::new();
        append_tool_round_to_history(
            &mut history,
            "assistant text".to_string(),
            &calls,
            &[result(None, "shell", "output", true, Vec::new(), false)],
            "unused",
            true,
        );
        assert_eq!(
            history[1]
                .tool_result
                .as_ref()
                .expect("typed result metadata")
                .tool_call_id,
            "native-id"
        );
    }
}
