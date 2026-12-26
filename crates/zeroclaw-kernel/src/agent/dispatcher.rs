use crate::tools::{Tool, ToolSpec};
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
        // Keep tool identity through context budgeting and media preparation.
        // Text-only providers render these messages at physical dispatch.
        NativeToolDispatcher.to_provider_messages(history)
    }
}

pub struct NativeToolDispatcher;

impl ToolDispatcher for NativeToolDispatcher {
    fn prompt_instructions(&self, _tools: &[Box<dyn Tool>]) -> String {
        String::new()
    }

    fn to_provider_messages(&self, history: &[ConversationMessage]) -> Vec<ChatMessage> {
        history
            .iter()
            .flat_map(ConversationMessage::chat_messages)
            .collect()
    }

    fn should_send_tool_specs(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroclaw_providers::ToolResultMessage;

    /// Write a throwaway PNG and return its absolute path string. An existing
    /// local image path is required for canonicalization to fire at all.
    fn write_temp_image(dir: &std::path::Path, name: &str) -> String {
        let image = dir.join(name);
        std::fs::write(&image, [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n']).unwrap();
        image.display().to_string()
    }

    fn native_tool_message_content(message: &ChatMessage) -> String {
        message.content.clone()
    }

    fn native_tool_message_attachments(message: &ChatMessage) -> serde_json::Value {
        serde_json::to_value(&message.attachments).unwrap()
    }

    #[test]
    fn native_unknown_provenance_bare_path_yields_no_attachments() {
        // A tool result stored WITHOUT provenance (empty `tool_name`, e.g.
        // reconstructed from a provider-wire message) still yields zero
        // attachments: provenance was never a promotion license, and the
        // stored text carries no declarations to read.
        let dir = tempfile::tempdir().unwrap();
        let path = write_temp_image(dir.path(), "history.png");
        let native = NativeToolDispatcher;

        let history = vec![ConversationMessage::ToolResults(vec![ToolResultMessage {
            success: None,
            attachments: Vec::new(),
            tool_call_id: "tc1".into(),
            content: format!("Saved image to {path}"),
            tool_name: String::new(),

            session_prompt_tool_result: false,
        }])];
        let messages = native.to_provider_messages(&history);
        assert_eq!(messages.len(), 1);
        assert_eq!(
            native_tool_message_content(&messages[0]),
            format!("Saved image to {path}"),
            "the body must stay verbatim"
        );
        assert_eq!(
            native_tool_message_attachments(&messages[0]),
            serde_json::json!([]),
            "unknown-provenance text must not be promoted on the read side"
        );
    }

    // ═══════════════════════════════════════════════════════════════════════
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

        let payload: serde_json::Value = serde_json::to_value(&messages[0]).unwrap();
        assert_eq!(payload["reasoning_content"].as_str(), Some("thinking step"));
        assert_eq!(payload["content"].as_str(), Some("answer"));
        assert!(payload["tool_calls"].is_array());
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

        let payload: serde_json::Value = serde_json::to_value(&messages[0]).unwrap();
        assert!(payload.get("reasoning_content").is_none());
    }

    #[test]
    fn xml_dispatcher_preserves_structure_until_provider_projection() {
        let dispatcher = XmlToolDispatcher;
        let history = vec![ConversationMessage::AssistantToolCalls {
            text: Some("answer".into()),
            tool_calls: vec![zeroclaw_providers::ToolCall {
                id: "tc_1".into(),
                name: "shell".into(),
                arguments: "{}".into(),
                extra_content: None,
            }],
            reasoning_content: Some("raw reasoning".into()),
        }];

        let messages = dispatcher.to_provider_messages(&history);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, "assistant");
        let payload: serde_json::Value = serde_json::to_value(&messages[0]).unwrap();
        assert_eq!(payload["content"], "answer");
        assert_eq!(payload["tool_calls"][0]["id"], "tc_1");
        assert_eq!(payload["reasoning_content"], "raw reasoning");
    }
}
