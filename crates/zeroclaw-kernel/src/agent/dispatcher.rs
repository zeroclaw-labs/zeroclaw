use crate::tools::{Tool, ToolSpec};
use std::fmt::Write;
use zeroclaw_api::tool_carrier::render_prompt_tool_carrier;
use zeroclaw_providers::{ChatMessage, ConversationMessage};

pub trait ToolDispatcher: Send + Sync {
    fn prompt_instructions(&self, tools: &[Box<dyn Tool>]) -> String;
    fn to_provider_messages(&self, history: &[ConversationMessage]) -> Vec<ChatMessage> {
        history
            .iter()
            .flat_map(ConversationMessage::chat_messages)
            .collect()
    }
    fn should_send_tool_specs(&self) -> bool;
}

#[derive(Default)]
pub struct XmlToolDispatcher;

impl XmlToolDispatcher {
    pub fn tool_specs(tools: &[Box<dyn Tool>]) -> Vec<ToolSpec> {
        tools.iter().map(|tool| tool.spec()).collect()
    }
}

impl ToolDispatcher for XmlToolDispatcher {
    fn prompt_instructions(&self, tools: &[Box<dyn Tool>]) -> String {
        if tools.is_empty() {
            return String::new();
        }

        // The tool-call formatting guidance has one home: `tool_call_format`.
        // Do not re-type it here — this builder and `loop_`'s had already
        // drifted once (this one was missing the `CRITICAL:` line and the
        // worked example), which made tool-use behavior depend on which
        // builder produced the prompt.
        //
        // The tool listing itself is deliberately NOT emitted here: for this
        // path `ToolsSection` in `agent::prompt` renders it, and duplicating
        // it caused double schema injection (see the dispatcher tests).
        super::tool_call_format::TOOL_CALL_PROTOCOL_INSTRUCTIONS.to_string()
    }

    fn should_send_tool_specs(&self) -> bool {
        false
    }

    fn to_provider_messages(&self, history: &[ConversationMessage]) -> Vec<ChatMessage> {
        history
            .iter()
            .flat_map(|message| match message {
                ConversationMessage::Chat(chat) => vec![chat.clone()],
                ConversationMessage::AssistantToolCalls {
                    text, tool_calls, ..
                } => {
                    let mut content = text.clone().unwrap_or_default();
                    for call in tool_calls {
                        if !content.is_empty() {
                            content.push('\n');
                        }
                        let arguments = serde_json::from_str::<serde_json::Value>(&call.arguments)
                            .unwrap_or_else(|_| serde_json::Value::String(call.arguments.clone()));
                        let envelope = serde_json::json!({
                            "name": call.name,
                            "arguments": arguments,
                        });
                        let _ = write!(content, "<tool_call>{envelope}</tool_call>");
                    }
                    vec![ChatMessage::assistant(content)]
                }
                ConversationMessage::ToolResults(results) => {
                    let mut content = String::new();
                    let attachments = results
                        .iter()
                        .flat_map(|result| result.attachments.iter().cloned())
                        .collect::<Vec<_>>();
                    for result in results {
                        let _ = writeln!(
                            content,
                            "<tool_result id=\"{}\">\n{}\n</tool_result>",
                            result.tool_call_id, result.content
                        );
                    }
                    vec![ChatMessage::user(render_prompt_tool_carrier(
                        &content,
                        &attachments,
                    ))]
                }
            })
            .collect()
    }
}

pub struct NativeToolDispatcher;

impl ToolDispatcher for NativeToolDispatcher {
    fn prompt_instructions(&self, _tools: &[Box<dyn Tool>]) -> String {
        String::new()
    }

    fn should_send_tool_specs(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // reasoning_content pass-through tests
    // ═══════════════════════════════════════════════════════════════════════

    #[test]
    fn native_to_provider_messages_includes_reasoning_content() {
        let dispatcher = NativeToolDispatcher;
        let history = vec![ConversationMessage::AssistantToolCalls {
            text: Some("answer".into()),
            tool_calls: vec![zeroclaw_providers::ToolCall {
                id: "tc_1".into(),
                name: "shell".into(),
                arguments: "{}".into(),
                extra_content: None,
            }],
            reasoning_content: Some("thinking step".into()),
        }];

        let messages = dispatcher.to_provider_messages(&history);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, "assistant");

        assert_eq!(
            messages[0].reasoning_content.as_deref(),
            Some("thinking step")
        );
        assert_eq!(messages[0].content, "answer");
        assert_eq!(messages[0].tool_calls.len(), 1);
        assert_eq!(messages[0].tool_calls[0].id, "tc_1");
    }

    #[test]
    fn native_to_provider_messages_omits_reasoning_content_when_none() {
        let dispatcher = NativeToolDispatcher;
        let history = vec![ConversationMessage::AssistantToolCalls {
            text: Some("answer".into()),
            tool_calls: vec![zeroclaw_providers::ToolCall {
                id: "tc_1".into(),
                name: "shell".into(),
                arguments: "{}".into(),
                extra_content: None,
            }],
            reasoning_content: None,
        }];

        let messages = dispatcher.to_provider_messages(&history);
        assert_eq!(messages.len(), 1);

        assert!(messages[0].reasoning_content.is_none());
        assert_eq!(
            messages[0].content,
            "answer\n<tool_call>{\"arguments\":{},\"name\":\"shell\"}</tool_call>"
        );
    }

    #[test]
    fn xml_dispatcher_renders_typed_rounds_at_provider_edge() {
        let dispatcher = XmlToolDispatcher;
        let history = vec![ConversationMessage::AssistantToolCalls {
            text: Some("answer".into()),
            tool_calls: vec![zeroclaw_providers::ToolCall {
                id: "tc_1".into(),
                name: "shell".into(),
                arguments: "{}".into(),
                extra_content: None,
            }],
            reasoning_content: Some("opaque continuation".into()),
        }];

        let messages = dispatcher.to_provider_messages(&history);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, "assistant");
        assert_eq!(messages[0].content, "answer");
        assert!(messages[0].tool_calls.is_empty());
        assert!(messages[0].reasoning_content.is_none());

        let results = dispatcher.to_provider_messages(&[ConversationMessage::ToolResults(vec![
            zeroclaw_providers::ToolResultMessage {
                session_prompt_tool_result: false,
                tool_call_id: "tc_1".into(),
                content: "done".into(),
                success: Some(true),
                tool_name: "shell".into(),
                attachments: Vec::new(),
            },
        ])]);
        assert_eq!(results.len(), 1);
        assert!(
            results[0].content.contains("<tool_result id=\"tc_1\">")
                && results[0].content.contains("done")
        );
    }
}
