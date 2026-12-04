//! History append for one tool round: the assistant message plus per-call
//! `role=tool` messages (native) or a `[Tool results]` user message (prompt
//! mode).
//!
//! Native history keeps tool calls, results and attachments as structured
//! fields. Prompt-mode providers receive the existing textual projection at
//! their provider edge.

use zeroclaw_api::tool_carrier::render_prompt_tool_carrier;
use zeroclaw_providers::{ChatMessage, ToolCall};

use super::results_collect::ToolRoundResult;

pub(crate) fn append_tool_round_to_history(
    history: &mut Vec<ChatMessage>,
    assistant_history_content: String,
    native_tool_calls: &[ToolCall],
    individual_results: &[ToolRoundResult],
    tool_results: &str,
    use_native_tools: bool,
) {
    if use_native_tools && !native_tool_calls.is_empty() {
        history.push(structured_assistant_message(
            &assistant_history_content,
            native_tool_calls,
        ));
    } else {
        history.push(ChatMessage::assistant(assistant_history_content));
    }
    if native_tool_calls.is_empty() {
        let all_results_have_ids = use_native_tools
            && !individual_results.is_empty()
            && individual_results
                .iter()
                .all(|result| result.tool_call_id.is_some());
        if all_results_have_ids {
            for result in individual_results {
                history.push(structured_tool_result(result));
            }
        } else {
            let round_attachments: Vec<_> = individual_results
                .iter()
                .flat_map(|result| result.attachments.iter().cloned())
                .collect();
            history.push(ChatMessage::user(render_prompt_tool_carrier(
                tool_results,
                &round_attachments,
            )));
        }
    } else {
        // `zip` would drop trailing results on any length divergence,
        // leaving a native tool_use id with no matching tool_result.
        // Pair on each result's own id instead.
        for (idx, result) in individual_results.iter().enumerate() {
            let resolved_id = result
                .tool_call_id
                .clone()
                .or_else(|| native_tool_calls.get(idx).map(|call| call.id.clone()));
            history.push(ChatMessage::tool_result(
                zeroclaw_api::model_provider::ToolResultMessage {
                    tool_call_id: resolved_id.unwrap_or_default(),
                    tool_name: result.tool_name.clone(),
                    content: result.output.clone(),
                    success: Some(result.success),
                    attachments: result.attachments.clone(),
                },
            ));
        }
    }
}

fn structured_assistant_message(content: &str, tool_calls: &[ToolCall]) -> ChatMessage {
    let (text, reasoning) = serde_json::from_str::<serde_json::Value>(content)
        .ok()
        .map(|value| {
            (
                value
                    .get("content")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                value
                    .get("reasoning_content")
                    .and_then(serde_json::Value::as_str)
                    .map(ToString::to_string),
            )
        })
        .unwrap_or_else(|| (content.to_string(), None));
    ChatMessage::assistant_tool_calls(text, tool_calls.to_vec(), reasoning)
}

fn structured_tool_result(result: &ToolRoundResult) -> ChatMessage {
    ChatMessage::tool_result(zeroclaw_api::model_provider::ToolResultMessage {
        tool_call_id: result.tool_call_id.clone().unwrap_or_default(),
        tool_name: result.tool_name.clone(),
        content: result.output.clone(),
        success: Some(result.success),
        attachments: result.attachments.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroclaw_api::media::{AttachmentKind, AttachmentReference};

    fn image(target: &str) -> AttachmentReference {
        AttachmentReference {
            target: target.to_string(),
            kind: AttachmentKind::Image,
        }
    }

    fn result(
        id: Option<&str>,
        output: &str,
        attachments: Vec<AttachmentReference>,
    ) -> ToolRoundResult {
        ToolRoundResult {
            tool_call_id: id.map(str::to_string),
            tool_name: "fixture".into(),
            output: output.to_string(),
            success: true,
            attachments,
        }
    }

    #[test]
    fn native_history_keeps_tool_result_fields_structured() {
        let mut history = Vec::new();
        append_tool_round_to_history(
            &mut history,
            "assistant text".to_string(),
            &[],
            &[result(
                Some("call-1"),
                "File: /tmp/shot.png",
                vec![image("/tmp/shot.png")],
            )],
            "ignored in native mode",
            true,
        );

        assert_eq!(history.len(), 2);
        assert_eq!(history[1].role, "tool");
        assert_eq!(
            history[1].tool_result.as_ref().unwrap().tool_call_id,
            "call-1"
        );
        assert_eq!(history[1].content, "File: /tmp/shot.png");
        assert_eq!(history[1].attachments, vec![image("/tmp/shot.png")]);
    }

    #[test]
    fn native_history_keeps_text_only_result_without_attachments() {
        let mut history = Vec::new();
        append_tool_round_to_history(
            &mut history,
            "assistant text".to_string(),
            &[],
            &[result(Some("call-1"), "plain output", Vec::new())],
            "ignored in native mode",
            true,
        );

        assert_eq!(history[1].content, "plain output");
        assert!(history[1].attachments.is_empty());
    }

    #[test]
    fn prompt_carrier_aggregates_round_attachments_in_one_count_header() {
        let mut history = Vec::new();
        append_tool_round_to_history(
            &mut history,
            "assistant text".to_string(),
            &[],
            &[
                result(
                    None,
                    "<tool_result name=\"image_info\">\nFile: /tmp/a.png\n</tool_result>",
                    vec![image("/tmp/a.png")],
                ),
                result(
                    None,
                    "<tool_result name=\"shell\">\nls\n</tool_result>",
                    Vec::new(),
                ),
            ],
            "<tool_result name=\"image_info\">\nFile: /tmp/a.png\n</tool_result>\n<tool_result name=\"shell\">\nls\n</tool_result>\n",
            false,
        );

        assert_eq!(history.len(), 2);
        assert_eq!(history[1].role, "user");
        let content = &history[1].content;
        assert!(content.starts_with("[Tool results]\n[Tool attachments: 1]\n"));
        assert!(content.contains("[IMAGE:/tmp/a.png]\n"));
        // Body keeps both outputs verbatim after the marker lines.
        assert!(content.contains("<tool_result name=\"shell\">\nls\n</tool_result>"));
        assert!(content.contains("<tool_result name=\"image_info\">"));
    }

    #[test]
    fn prompt_carrier_zero_attachments_writes_zero_header() {
        let mut history = Vec::new();
        append_tool_round_to_history(
            &mut history,
            "assistant text".to_string(),
            &[],
            &[result(None, "text only", Vec::new())],
            "text only",
            false,
        );

        let content = &history[1].content;
        assert_eq!(
            content.lines().take(2).collect::<Vec<_>>(),
            vec!["[Tool results]", "[Tool attachments: 0]"],
            "zero attachments still declare the count line"
        );
        assert!(content.ends_with("text only"));
    }

    #[test]
    fn id_fallback_pairs_result_with_native_call_id() {
        let calls = vec![ToolCall {
            id: "native-id-1".to_string(),
            name: "shell".to_string(),
            arguments: "{}".to_string(),
            extra_content: None,
        }];
        let mut history = Vec::new();
        append_tool_round_to_history(
            &mut history,
            "assistant text".to_string(),
            &calls,
            &[result(None, "output", Vec::new())],
            "unused",
            true,
        );

        let value: serde_json::Value = serde_json::from_str(&history[1].content).unwrap();
        assert_eq!(value["tool_call_id"], "native-id-1");
    }
}
