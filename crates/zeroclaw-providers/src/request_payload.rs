/// Request-local view of structured tool history at the provider boundary.
/// Explicit fields own the identity, reasoning and attachments; visible
/// content is never decoded when those fields are present. The fallback only
/// accepts legacy flat messages supplied by an external/provider-edge caller;
/// native session storage and the runtime pipeline use typed fields.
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

    // Provider-edge compatibility for legacy flat callers. This does not
    // participate in native session persistence or runtime context assembly.
    serde_json::from_str(&message.content).ok()
}

pub(crate) fn non_empty_string_field(value: &serde_json::Value, field: &str) -> Option<String> {
    value
        .get(field)
        .and_then(serde_json::Value::as_str)
        .filter(|content| !content.trim().is_empty())
        .map(ToString::to_string)
}
