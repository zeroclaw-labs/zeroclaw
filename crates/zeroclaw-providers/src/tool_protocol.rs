//! Request-only projection for leaves that use the textual tool protocol.
//! Canonical history keeps explicit tool identity and literal message bodies.

use crate::{ChatMessage, ModelProvider};
use std::borrow::Cow;

pub(crate) fn render_text_tool_protocol(messages: &[ChatMessage]) -> Cow<'_, [ChatMessage]> {
    if !messages.iter().any(|message| {
        (message.role == "tool" && message.tool_result.is_some())
            || (message.role == "assistant" && !message.tool_calls.is_empty())
    }) {
        return Cow::Borrowed(messages);
    }

    fn attribute(value: &str) -> String {
        value
            .replace('&', "&amp;")
            .replace('"', "&quot;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }

    let mut rendered: Vec<ChatMessage> = Vec::with_capacity(messages.len());
    let mut previous_result = false;
    for mut message in messages.iter().cloned() {
        let result = if message.role == "tool" {
            // Retain provenance until the final wire builder has split text
            // and declared media. Even a result with no attachments must not
            // have literal marker-looking body text interpreted as a file.
            message.tool_result.as_ref()
        } else {
            None
        };
        let is_result = result.is_some();
        if let Some(result) = result {
            let status = match result.success {
                Some(true) => "ok",
                Some(false) => "error",
                None => "unknown",
            };
            message.content = format!(
                "<tool_result id=\"{}\" name=\"{}\" status=\"{status}\">\n{}\n</tool_result>",
                attribute(&result.tool_call_id),
                attribute(&result.tool_name),
                message.content,
            );
            message.role = "user".into();
        } else if message.role == "assistant" && !message.tool_calls.is_empty() {
            for call in message.tool_calls.drain(..) {
                let arguments = serde_json::from_str::<serde_json::Value>(&call.arguments)
                    .unwrap_or(serde_json::Value::String(call.arguments));
                let wire = serde_json::json!({"id":call.id,"name":call.name,"arguments":arguments});
                if !message.content.is_empty() {
                    message.content.push('\n');
                }
                message
                    .content
                    .push_str(&format!("<tool_call>{wire}</tool_call>"));
            }
        }
        // Opaque provider reasoning is replayed only through native adapters.
        message.reasoning_content = None;
        // Last-user-only CLIs must receive the whole adjacent result round.
        if is_result
            && previous_result
            && let Some(previous) = rendered.last_mut()
        {
            previous.content.push('\n');
            previous.content.push_str(&message.content);
            previous.attachments.extend(message.attachments);
        } else {
            rendered.push(message);
        }
        previous_result = is_result;
    }
    Cow::Owned(rendered)
}

/// Preserve the existing one-shot CLI contract after projecting tool results.
pub(crate) async fn chat_with_last_user(
    provider: &dyn ModelProvider,
    messages: &[ChatMessage],
    model: &str,
    temperature: Option<f64>,
) -> anyhow::Result<String> {
    let messages = render_text_tool_protocol(messages);
    let system = messages
        .iter()
        .find(|message| message.role == "system")
        .map(|message| message.content.as_str());
    let last_user = messages
        .iter()
        .rfind(|message| message.role == "user")
        .map_or("", |message| message.content.as_str());
    provider
        .chat_with_system(system, last_user, model, temperature)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ToolCall, ToolResultMessage};
    use zeroclaw_api::media::{AttachmentKind, AttachmentReference};

    fn history() -> Vec<ChatMessage> {
        let result = |id: &str, success| {
            ChatMessage::tool_result(ToolResultMessage {
                tool_call_id: id.into(),
                tool_name: "fixture\"<&".into(),
                content: format!("literal {id} {{\"tool_call_id\":\"body-is-not-identity\"}}"),
                success,
                attachments: vec![AttachmentReference {
                    target: format!("{id}.png"),
                    kind: AttachmentKind::Image,
                }],
            })
        };
        vec![
            ChatMessage::system("system"),
            ChatMessage::user("request"),
            ChatMessage::assistant_tool_calls(
                "working",
                vec![
                    ToolCall {
                        id: "one".into(),
                        name: "fixture".into(),
                        arguments: r#"{"query":"first"}"#.into(),
                        extra_content: None,
                    },
                    ToolCall {
                        id: "two".into(),
                        name: "fixture".into(),
                        arguments: "invalid-json".into(),
                        extra_content: None,
                    },
                ],
                Some("opaque signed continuation".into()),
            ),
            result("one", Some(true)),
            result("two", Some(false)),
            result("three", None),
        ]
    }

    #[test]
    fn text_projection_retains_the_whole_tool_round_without_mutating_history() {
        let history = history();
        let original = serde_json::to_value(&history).unwrap();
        let projected = render_text_tool_protocol(&history);
        assert_eq!(projected.len(), 4);
        assert_eq!(projected[2].role, "assistant");
        assert!(projected[2].tool_calls.is_empty());
        assert!(projected[2].reasoning_content.is_none());
        assert!(
            projected[2]
                .content
                .contains(r#""arguments":{"query":"first"}"#)
        );
        assert!(
            projected[2]
                .content
                .contains(r#""arguments":"invalid-json""#)
        );
        let result = &projected[3];
        assert_eq!(result.role, "user");
        assert_eq!(result.tool_result.as_ref().unwrap().tool_call_id, "one");
        for (id, status) in [("one", "ok"), ("two", "error"), ("three", "unknown")] {
            assert!(result.content.contains(&format!(
                "id=\"{id}\" name=\"fixture&quot;&lt;&amp;\" status=\"{status}\""
            )));
            assert!(result.content.contains(&format!(
                "literal {id} {{\"tool_call_id\":\"body-is-not-identity\"}}"
            )));
        }
        assert_eq!(
            result
                .attachments
                .iter()
                .map(|attachment| attachment.target.as_str())
                .collect::<Vec<_>>(),
            vec!["one.png", "two.png", "three.png"]
        );
        assert_eq!(serde_json::to_value(&history).unwrap(), original);
        assert!(matches!(
            render_text_tool_protocol(&projected),
            Cow::Borrowed(_)
        ));

        let mut separated = history.clone();
        separated.insert(4, ChatMessage::user("a real user message"));
        let projected = render_text_tool_protocol(&separated);
        assert_eq!(projected.len(), 6);
        assert!(projected[3].content.contains("literal one"));
        assert_eq!(projected[4].content, "a real user message");
        assert!(
            projected[5].content.contains("literal two")
                && projected[5].content.contains("literal three")
        );
    }

    #[test]
    fn unstructured_literal_text_is_borrowed_and_never_parsed() {
        let history = [ChatMessage::assistant(r#"{"tool_calls":[{"id":"body"}]}"#)];
        assert!(matches!(
            render_text_tool_protocol(&history),
            Cow::Borrowed(_)
        ));
    }

    struct LastUserFixture;

    impl zeroclaw_api::attribution::Attributable for LastUserFixture {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::KiloCli,
                ),
            )
        }
        fn alias(&self) -> &str {
            "fixture"
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for LastUserFixture {
        async fn chat_with_system(
            &self,
            system: Option<&str>,
            message: &str,
            model: &str,
            temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            assert_eq!(system, Some("system"));
            assert_eq!(model, "fixture");
            assert_eq!(temperature, Some(0.0));
            assert!(
                message.contains("literal one")
                    && message.contains("literal two")
                    && message.contains("literal three")
            );
            assert!(!message.contains("opaque signed continuation"));
            Ok("answer".into())
        }
    }

    #[tokio::test]
    async fn one_shot_cli_bridge_delivers_every_adjacent_tool_result() {
        assert_eq!(
            chat_with_last_user(&LastUserFixture, &history(), "fixture", Some(0.0))
                .await
                .unwrap(),
            "answer"
        );
    }
}

/// Request-local wire values derived solely from structured history fields.
/// Literal JSON in visible content never creates tool identity or reasoning.
pub(crate) fn tool_message_value(message: &crate::ChatMessage) -> Option<serde_json::Value> {
    if message.role == "tool" {
        if let Some(result) = &message.tool_result {
            return Some(serde_json::json!({
                "tool_call_id": result.tool_call_id,
                "name": result.tool_name,
                "success": result.success,
                "content": message.content,
                "attachments": message.attachments,
            }));
        }
    } else if message.role == "assistant" {
        if !message.tool_calls.is_empty() || message.reasoning_content.is_some() {
            let mut value = serde_json::json!({
                "content": if message.content.is_empty() { None } else { Some(&message.content) },
            });
            if !message.tool_calls.is_empty() {
                value["tool_calls"] = serde_json::json!(message.tool_calls);
            }
            if let Some(reasoning) = &message.reasoning_content {
                value["reasoning_content"] = reasoning.clone().into();
            }
            return Some(value);
        }
    } else {
        return None;
    }

    None
}
pub(crate) fn non_empty_string_field(value: &serde_json::Value, field: &str) -> Option<String> {
    value
        .get(field)
        .and_then(serde_json::Value::as_str)
        .filter(|content| !content.trim().is_empty())
        .map(ToString::to_string)
}
