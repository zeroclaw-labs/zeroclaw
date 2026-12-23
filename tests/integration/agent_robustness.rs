//! TG4: Agent Loop Robustness Tests

use crate::support::helpers::{build_agent, text_response, tool_response};
use crate::support::{
    CountingTool, EchoTool, FailingTool, MockModelProvider, RecordingModelProvider,
};
use zeroclaw::providers::{ChatResponse, ToolCall};
use zeroclaw::tools::Tool;

async fn check_tool_recovery(
    calls: Vec<ToolCall>,
    tools: Vec<Box<dyn Tool>>,
    expected_results: &[(&str, &str)],
) {
    let (provider, requests) = RecordingModelProvider::new(vec![
        tool_response(calls),
        text_response("completed after dispatch"),
    ]);
    let mut agent = build_agent(Box::new(provider), tools);
    assert_eq!(
        agent.turn("use the requested tools").await.unwrap(),
        "completed after dispatch"
    );
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let results: Vec<(String, String)> = requests[1]
        .iter()
        .filter_map(|message| {
            message
                .tool_result
                .as_ref()
                .map(|result| (result.tool_call_id.clone(), message.content.clone()))
        })
        .collect();
    assert_eq!(results.len(), expected_results.len());
    for &(id, content) in expected_results {
        let result = results
            .iter()
            .find(|(result_id, _)| result_id == id)
            .unwrap_or_else(|| panic!("missing result for {id} in {results:?}"));
        assert_eq!(result.1, content, "tool result for {id}");
    }
}

// ═════════════════════════════════════════════════════════════════════════════
// TG4.1: Malformed tool call recovery
// ═════════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn agent_recovers_from_text_with_xml_residue() {
    let model_provider = Box::new(MockModelProvider::new(vec![text_response(
        "Here is the result. Some leftover </tool_call> text after.",
    )]));

    let mut agent = build_agent(model_provider, vec![Box::new(EchoTool)]);
    let response = agent.turn("test").await.unwrap();
    assert_eq!(
        response,
        "Here is the result. Some leftover </tool_call> text after."
    );
}

#[tokio::test]
async fn agent_handles_tool_call_with_empty_arguments() {
    check_tool_recovery(
        vec![ToolCall {
            id: "tc1".into(),
            name: "echo".into(),
            arguments: "{}".into(),
            extra_content: None,
        }],
        vec![Box::new(EchoTool)],
        &[("tc1", "(empty)")],
    )
    .await;
}

#[tokio::test]
async fn agent_handles_nonexistent_tool_gracefully() {
    check_tool_recovery(
        vec![ToolCall {
            id: "tc1".into(),
            name: "absolutely_nonexistent_tool".into(),
            arguments: "{}".into(),
            extra_content: None,
        }],
        vec![Box::new(EchoTool)],
        &[("tc1", "Unknown tool: absolutely_nonexistent_tool")],
    )
    .await;
}

// ═════════════════════════════════════════════════════════════════════════════
// TG4.2: Tool failure cascade handling
// ═════════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn agent_handles_failing_tool() {
    check_tool_recovery(
        vec![ToolCall {
            id: "tc1".into(),
            name: "failing_tool".into(),
            arguments: "{}".into(),
            extra_content: None,
        }],
        vec![Box::new(FailingTool)],
        &[("tc1", "Error: Service unavailable: connection timeout")],
    )
    .await;
}

#[tokio::test]
async fn agent_handles_mixed_tool_success_and_failure() {
    check_tool_recovery(
        vec![
            ToolCall {
                id: "tc1".into(),
                name: "echo".into(),
                arguments: r#"{"message": "success"}"#.into(),
                extra_content: None,
            },
            ToolCall {
                id: "tc2".into(),
                name: "failing_tool".into(),
                arguments: "{}".into(),
                extra_content: None,
            },
        ],
        vec![Box::new(EchoTool), Box::new(FailingTool)],
        &[
            ("tc1", "success"),
            ("tc2", "Error: Service unavailable: connection timeout"),
        ],
    )
    .await;
}

// ═════════════════════════════════════════════════════════════════════════════
// TG4.3: Iteration limit enforcement
// ═════════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn agent_respects_max_tool_iterations() {
    let (counting_tool, count) = CountingTool::new();

    let limit = zeroclaw::config::schema::ResolvedRuntime::default().max_tool_iterations;
    let responses = (0..=limit)
        .map(|i| {
            tool_response(vec![ToolCall {
                id: format!("tc_{i}"),
                name: "counter".into(),
                arguments: serde_json::json!({"index": i}).to_string(),
                extra_content: None,
            }])
        })
        .collect();
    let mut agent = build_agent(
        Box::new(MockModelProvider::new(responses)),
        vec![Box::new(counting_tool)],
    );
    let err = agent
        .turn("keep calling tools")
        .await
        .expect_err("expected iteration cap");
    assert_eq!(
        err.to_string(),
        format!("Agent exceeded maximum tool iterations ({limit})")
    );
    assert!(limit > 0);
    assert_eq!(*count.lock().unwrap(), limit);
}

// ═════════════════════════════════════════════════════════════════════════════
// TG4.4: Empty and whitespace responses
// ═════════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn agent_handles_empty_provider_responses() {
    for text in [None, Some(String::new()), Some("  \n\t ".to_string())] {
        let blank = ChatResponse {
            text,
            tool_calls: vec![],
            usage: None,
            reasoning_content: None,
            output_blocks: Vec::new(),
        };
        let (provider, requests) = RecordingModelProvider::new(vec![blank]);
        let mut agent = build_agent(Box::new(provider), vec![Box::new(EchoTool)]);
        let err = agent
            .turn("test")
            .await
            .expect_err("empty model completion should fail");
        assert!(!requests.lock().unwrap().is_empty());
        assert!(
            err.is::<zeroclaw_api::model_provider::SemanticEmptyTerminalCompletion>(),
            "{err:#}"
        );
    }
}

// ═════════════════════════════════════════════════════════════════════════════
// TG4.5: Tool call with special content
// ═════════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn agent_handles_unicode_tool_arguments() {
    check_tool_recovery(
        vec![ToolCall {
            id: "tc1".into(),
            name: "echo".into(),
            arguments: r#"{"message": "こんにちは世界 🌍"}"#.into(),
            extra_content: None,
        }],
        vec![Box::new(EchoTool)],
        &[("tc1", "こんにちは世界 🌍")],
    )
    .await;
}

#[tokio::test]
async fn agent_handles_nested_json_tool_arguments() {
    check_tool_recovery(
        vec![ToolCall {
            id: "tc1".into(),
            name: "echo".into(),
            arguments: r#"{"message": "{\"nested\": true, \"deep\": {\"level\": 3}}"}"#.into(),
            extra_content: None,
        }],
        vec![Box::new(EchoTool)],
        &[("tc1", "{\"nested\": true, \"deep\": {\"level\": 3}}")],
    )
    .await;
}

#[tokio::test]
async fn agent_handles_sequential_tool_then_text() {
    check_tool_recovery(
        vec![ToolCall {
            id: "tc1".into(),
            name: "echo".into(),
            arguments: r#"{"message": "step 1"}"#.into(),
            extra_content: None,
        }],
        vec![Box::new(EchoTool)],
        &[("tc1", "step 1")],
    )
    .await;
}
