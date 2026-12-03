//! Stateless Chat Completions wire output. Provider adapters own transport,
//! credentials and request policy; this module owns received content projection.
use crate::traits::{
    ChatResponse as ProviderChatResponse, TokenUsage, ToolCall as ProviderToolCall,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ToolCall {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub(crate) kind: Option<String>,
    pub(crate) function: FunctionCall,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) extra_content: Option<serde_json::Value>,
    #[serde(flatten)]
    pub(crate) extensions: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct FunctionCall {
    pub(crate) name: String,
    pub(crate) arguments: String,
    #[serde(flatten)]
    pub(crate) extensions: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Response {
    pub(crate) choices: Vec<Choice>,
    #[serde(default)]
    pub(crate) usage: Option<UsageInfo>,
    #[serde(default)]
    pub(crate) model: Option<String>,
    #[serde(flatten)]
    pub(crate) extensions: serde_json::Map<String, serde_json::Value>,
}

impl Response {
    pub(crate) fn into_response(self, provider_name: &str) -> anyhow::Result<ProviderChatResponse> {
        use zeroclaw_api::model_provider::ProviderOutputBlock;
        let message = self
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"model_provider":provider_name})),
                    "chat_completions: empty choices in response"
                );
                anyhow::Error::msg(format!("No response from {provider_name}"))
            })?
            .into_message();
        let mut response = message.into_response();
        if let Some(model) = self.model {
            response.output_blocks.push(ProviderOutputBlock::ProtocolMetadata {
                metadata: serde_json::json!({"kind":"served_attribution", "protocol":"chat_completions", "model":model, "source":"provider_response"}),
            });
        }
        if !self.extensions.is_empty() {
            response.output_blocks.push(ProviderOutputBlock::ProtocolMetadata {
                metadata: serde_json::json!({"kind":"content_metadata", "type_name":"response_metadata", "protocol":"chat_completions", "fields":self.extensions}),
            });
        }
        if let Some(usage) = self.usage {
            let mut details = usage.extensions;
            let (cached_input_tokens, cache_creation_input_tokens) =
                if let Some(prompt) = usage.prompt_tokens_details {
                    if !prompt.extensions.is_empty() {
                        details.insert("prompt_tokens_details".into(), prompt.extensions.into());
                    }
                    (prompt.cached_tokens, prompt.cache_write_tokens)
                } else {
                    (None, None)
                };
            response.usage = Some(TokenUsage {
                input_tokens: usage.prompt_tokens,
                output_tokens: usage.completion_tokens,
                cached_input_tokens,
                cache_creation_input_tokens,
            });
            if !details.is_empty() {
                response.output_blocks.push(ProviderOutputBlock::ProtocolMetadata {
                    metadata: serde_json::json!({"kind":"content_metadata", "type_name":"usage_details", "protocol":"chat_completions", "fields":details}),
                });
            }
        }
        Ok(response)
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct UsageInfo {
    #[serde(default)]
    pub(crate) prompt_tokens: Option<u64>,
    #[serde(default)]
    pub(crate) completion_tokens: Option<u64>,
    /// Per-category prompt-token breakdown. Only present when the upstream
    /// provider returns cached-token accounting. Absent for providers that
    /// do not support prompt caching.
    #[serde(default)]
    pub(crate) prompt_tokens_details: Option<PromptTokensDetails>,
    #[serde(flatten)]
    pub(crate) extensions: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PromptTokensDetails {
    #[serde(default)]
    pub(crate) cached_tokens: Option<u64>,
    #[serde(default)]
    pub(crate) cache_write_tokens: Option<u64>,
    #[serde(flatten)]
    pub(crate) extensions: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Choice {
    pub(crate) message: Message,
    #[serde(default)]
    pub(crate) finish_reason: Option<String>,
    #[serde(flatten)]
    pub(crate) extensions: serde_json::Map<String, serde_json::Value>,
}
impl Choice {
    fn into_message(mut self) -> Message {
        if let Some(reason) = self.finish_reason {
            self.message.output_blocks.push(zeroclaw_api::model_provider::ProviderOutputBlock::ProtocolMetadata {
                metadata: serde_json::json!({"kind":"finish", "protocol":"chat_completions", "finish_reason":reason}),
            });
        }
        if !self.extensions.is_empty() {
            self.message.output_blocks.push(zeroclaw_api::model_provider::ProviderOutputBlock::ProtocolMetadata {
                metadata: serde_json::json!({"kind":"content_metadata", "type_name":"choice_metadata", "protocol":"chat_completions", "fields":self.extensions}),
            });
        }
        self.message
    }
}

#[derive(Debug, Deserialize)]
#[serde(from = "RawMessage")]
pub(crate) struct Message {
    pub(crate) content: Option<String>,
    pub(crate) reasoning_content: Option<String>,
    pub(crate) tool_calls: Option<Vec<ToolCall>>,
    pub(crate) output_blocks: Vec<zeroclaw_api::model_provider::ProviderOutputBlock>,
}
#[derive(Debug, Deserialize)]
struct RawMessage {
    #[serde(default)]
    pub(crate) content: Option<serde_json::Value>,
    /// Reasoning/thinking models may return output in `reasoning_content`.
    #[serde(default)]
    pub(crate) reasoning_content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
    #[serde(default)]
    pub(crate) tool_calls: Option<Vec<ToolCall>>,
    #[serde(flatten)]
    pub(crate) extensions: serde_json::Map<String, serde_json::Value>,
}
impl From<RawMessage> for Message {
    fn from(raw: RawMessage) -> Self {
        use zeroclaw_api::model_provider::ProviderOutputBlock;
        let (content, mut output_blocks) = crate::output::assistant_content(raw.content.as_ref());
        let reasoning_blocks = [
            ("reasoning_content", raw.reasoning_content.as_ref()),
            ("reasoning", raw.reasoning.as_ref()),
        ]
        .into_iter()
        .filter_map(|(representation, text)| {
            text.map(|text| ProviderOutputBlock::Reasoning {
                representation: representation.into(),
                bytes: text.as_bytes().to_vec(),
                replay_requirement: "provider_defined".into(),
            })
        });
        drop(output_blocks.splice(0..0, reasoning_blocks));
        if let Some(calls) = &raw.tool_calls {
            for call in calls {
                output_blocks.extend(crate::output::chat_tool_metadata(
                    call.id.as_deref(),
                    &call.extensions,
                    Some(&call.function.extensions),
                ));
            }
        }
        for (name, content) in raw.extensions {
            if name == "role" {
                continue;
            }
            if name == "audio" {
                output_blocks.extend(crate::output::content_blocks(
                    &serde_json::json!({"type":"audio","source":content}),
                ));
            } else {
                output_blocks.push(ProviderOutputBlock::Other {
                    type_name: format!("assistant.{name}"),
                    content,
                });
            }
        }
        Self {
            content,
            reasoning_content: raw.reasoning_content.or(raw.reasoning),
            tool_calls: raw.tool_calls,
            output_blocks,
        }
    }
}

impl Message {
    pub(crate) fn into_response(self) -> ProviderChatResponse {
        let reasoning_content = self.reasoning_content.clone();
        let mut output_blocks = self.output_blocks;
        let tool_calls = self
            .tool_calls
            .unwrap_or_default()
            .into_iter()
            .map(|tc| {
                let id = tc.id.clone().unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                if tc.id.is_none() {
                    output_blocks.push(zeroclaw_api::model_provider::ProviderOutputBlock::ProtocolMetadata {
                        metadata: serde_json::json!({"kind":"content_metadata", "type_name":"tool_call_identity", "fields":{"call_id":id, "provider_call_id":tc.id}}),
                    });
                }
                ProviderToolCall {
                    id,
                    name: tc.function.name,
                    arguments: tc.function.arguments,
                    extra_content: tc.extra_content,
                }
            })
            .collect::<Vec<_>>();

        output_blocks.extend(
            tool_calls
                .iter()
                .cloned()
                .map(|call| zeroclaw_api::model_provider::ProviderOutputBlock::ToolCall { call }),
        );
        ProviderChatResponse {
            output_blocks,
            text: self.content,
            tool_calls,
            usage: None,
            reasoning_content,
        }
    }
}
