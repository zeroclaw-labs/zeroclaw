//! Stateless DTOs for the Ollama `/api/chat` wire shape.
//!
//! Providers own transport and policy. This module only shares the neutral
//! request/response representation used by servers that speak this protocol.

use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize)]
pub(super) struct ChatRequest {
    pub(super) model: String,
    pub(super) messages: Vec<Message>,
    pub(super) stream: bool,
    pub(super) options: Options,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) think: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tools: Option<Vec<serde_json::Value>>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct Message {
    pub(super) role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) images: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tool_calls: Option<Vec<OutgoingToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tool_name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct OutgoingToolCall {
    #[serde(rename = "type")]
    pub(super) kind: String,
    pub(super) function: OutgoingFunction,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct OutgoingFunction {
    pub(super) name: String,
    pub(super) arguments: serde_json::Value,
}

#[derive(Debug, Serialize)]
pub(super) struct Options {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) num_ctx: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) num_predict: Option<i32>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ApiChatResponse {
    #[serde(default)]
    pub(super) model: Option<String>,
    pub(super) message: ResponseMessage,
    #[serde(default)]
    pub(super) done: Option<bool>,
    #[serde(default)]
    pub(super) done_reason: Option<String>,
    #[serde(default)]
    pub(super) prompt_eval_count: Option<u64>,
    #[serde(default)]
    pub(super) eval_count: Option<u64>,
    #[serde(flatten)]
    pub(super) extensions: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ResponseMessage {
    #[serde(default)]
    pub(super) content: String,
    #[serde(default)]
    pub(super) tool_calls: Vec<OllamaToolCall>,
    /// Some models return a `thinking` field with internal reasoning.
    #[serde(default)]
    pub(super) thinking: Option<String>,
    #[serde(flatten)]
    pub(super) extensions: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub(super) struct OllamaToolCall {
    pub(super) id: Option<String>,
    pub(super) function: OllamaFunction,
    #[serde(flatten)]
    pub(super) extensions: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub(super) struct OllamaFunction {
    pub(super) name: String,
    #[serde(default)]
    pub(super) arguments: serde_json::Value,
    #[serde(flatten)]
    pub(super) extensions: serde_json::Map<String, serde_json::Value>,
}

impl ApiChatResponse {
    /// Received content has one wire owner. Execution identities/names may be
    /// normalized by an adapter, but original argument bytes and opaque fields
    /// remain observations rather than that execution projection.
    pub(super) fn output_blocks(
        &self,
        execution_calls: &[zeroclaw_api::model_provider::ToolCall],
    ) -> Vec<zeroclaw_api::model_provider::ProviderOutputBlock> {
        use zeroclaw_api::model_provider::{ProviderOutputBlock, ToolCall};
        let mut blocks = Vec::new();
        if let Some(thinking) = &self.message.thinking {
            blocks.push(ProviderOutputBlock::Reasoning {
                representation: "ollama.thinking".into(),
                bytes: thinking.as_bytes().to_vec(),
                replay_requirement: "provider_defined".into(),
            });
        }
        let mut remaining = self.message.content.as_str();
        while let Some(start) = remaining.find("<think>") {
            if start > 0 {
                blocks.push(ProviderOutputBlock::Text {
                    text: remaining[..start].into(),
                });
            }
            let after_start = &remaining[start + "<think>".len()..];
            let tail = after_start
                .split_once("</think>")
                .map_or("", |(_, tail)| tail);
            blocks.push(ProviderOutputBlock::Reasoning {
                representation: "ollama.think_tag".into(),
                // Include delimiters so a closed and an interrupted inline
                // representation never collapse to the same stored bytes.
                bytes: remaining.as_bytes()[start..remaining.len() - tail.len()].to_vec(),
                replay_requirement: "provider_defined".into(),
            });
            remaining = tail;
        }
        // An empty observed text block distinguishes a thinking-only response
        // from a display fallback. Capture must not store invented answer text.
        blocks.push(ProviderOutputBlock::Text {
            text: remaining.into(),
        });
        for (index, raw) in self.message.tool_calls.iter().enumerate() {
            let execution = execution_calls.get(index);
            let id = execution
                .map(|call| call.id.as_str())
                .or(raw.id.as_deref())
                .unwrap_or("");
            let name = execution
                .map(|call| call.name.as_str())
                .unwrap_or(&raw.function.name);
            blocks.push(ProviderOutputBlock::ToolCall {
                call: ToolCall {
                    id: id.into(),
                    name: name.into(),
                    arguments: raw
                        .function
                        .arguments
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| raw.function.arguments.to_string()),
                    extra_content: None,
                },
            });
            blocks.extend(crate::output::chat_tool_metadata(
                Some(id),
                &raw.extensions,
                Some(&raw.function.extensions),
            ));
            if raw.id.as_deref() != Some(id) || raw.function.name != name {
                blocks.push(ProviderOutputBlock::ProtocolMetadata {
                    metadata: serde_json::json!({"kind":"content_metadata","type_name":"tool_call_identity","fields":{"call_id":id,"provider_call_id":raw.id,"provider_name":raw.function.name}}),
                });
            }
        }
        if let Some(model) = &self.model {
            blocks.push(ProviderOutputBlock::ProtocolMetadata {
                metadata: serde_json::json!({"kind":"served_attribution","protocol":"ollama","model":model}),
            });
        }
        if self.done.is_some() || self.done_reason.is_some() {
            blocks.push(ProviderOutputBlock::ProtocolMetadata {
                metadata: serde_json::json!({"kind":"finish","protocol":"ollama","done_reason":self.done_reason,"done":self.done}),
            });
        }
        for (name, fields) in [
            ("response", &self.extensions),
            ("message", &self.message.extensions),
        ] {
            if !fields.is_empty() {
                blocks.push(ProviderOutputBlock::ProtocolMetadata {
                    metadata: serde_json::json!({"kind":"content_metadata","type_name":format!("ollama.{name}"),"fields":fields}),
                });
            }
        }
        blocks
    }
}
