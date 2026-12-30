//! TG7: ModelProvider Schema Conformance Tests

use zeroclaw::providers::traits::{ChatMessage, ChatResponse, ToolCall};

// ─────────────────────────────────────────────────────────────────────────────
// ChatMessage serialization
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn chat_message_constructors_assign_roles_and_preserve_content() {
    let cases = [
        (ChatMessage::system("system text"), "system", "system text"),
        (ChatMessage::user("user text"), "user", "user text"),
        (
            ChatMessage::assistant("assistant text"),
            "assistant",
            "assistant text",
        ),
        (ChatMessage::tool("tool text"), "tool", "tool text"),
    ];

    for (message, expected_role, expected_content) in cases {
        assert_eq!(message.role, expected_role);
        assert_eq!(message.content, expected_content);
    }
}

#[test]
fn chat_message_serializes_to_json_with_required_fields() {
    let msg = ChatMessage::user("test message");
    let json = serde_json::to_value(&msg).unwrap();

    assert_eq!(json["role"], "user");
    assert_eq!(json["content"], "test message");
}

#[test]
fn chat_message_json_roundtrip() {
    let original = ChatMessage::assistant("response text");
    let json_str = serde_json::to_string(&original).unwrap();
    let parsed: ChatMessage = serde_json::from_str(&json_str).unwrap();

    assert_eq!(parsed.role, original.role);
    assert_eq!(parsed.content, original.content);
}

// ─────────────────────────────────────────────────────────────────────────────
// ToolCall serialization- tool_call_id field)
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn tool_call_id_preserved_in_serialization() {
    let tc = ToolCall {
        id: "call_deepseek_42".into(),
        name: "shell".into(),
        arguments: r#"{"command": "ls"}"#.into(),
        extra_content: None,
    };

    let json = serde_json::to_value(&tc).unwrap();
    assert_eq!(json["id"], "call_deepseek_42");
    assert_eq!(json["name"], "shell");
    assert_eq!(json["arguments"], r#"{"command": "ls"}"#);

    let json_str = serde_json::to_string(&tc).unwrap();
    let parsed: ToolCall = serde_json::from_str(&json_str).unwrap();

    assert_eq!(
        parsed.id, "call_deepseek_42",
        "tool_call_id must survive roundtrip"
    );
    assert_eq!(parsed.name, "shell");
}

// ─────────────────────────────────────────────────────────────────────────────
// ChatResponse structure
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn chat_response_text_only() {
    let resp = ChatResponse {
        text: Some("Hello world".into()),
        tool_calls: vec![],
        usage: None,
        reasoning_content: None,
        output_blocks: vec![],
    };

    assert_eq!(resp.text_or_empty(), "Hello world");
    assert!(!resp.has_tool_calls());
}

#[test]
fn chat_response_with_tool_calls() {
    let resp = ChatResponse {
        text: Some(String::new()),
        tool_calls: vec![ToolCall {
            id: "tc_1".into(),
            name: "echo".into(),
            arguments: "{}".into(),
            extra_content: None,
        }],
        usage: None,
        reasoning_content: None,
        output_blocks: vec![],
    };

    assert!(resp.has_tool_calls());
}

#[test]
fn chat_response_text_or_empty_handles_none() {
    let resp = ChatResponse {
        text: None,
        tool_calls: vec![],
        usage: None,
        reasoning_content: None,
        output_blocks: vec![],
    };

    assert_eq!(resp.text_or_empty(), "");
}
