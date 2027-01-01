//! Comprehensive agent-loop test suite.

use crate::agent::agent::Agent;
use crate::agent::dispatcher::{
    NativeToolDispatcher, ToolDispatcher, ToolExecutionResult, XmlToolDispatcher,
};
use crate::approval::ApprovalManager;
use crate::observability::{NoopObserver, Observer};
use crate::security::AutonomyLevel;
use crate::tools::{Tool, ToolOutput, ToolResult};
use anyhow::Result;
use async_trait::async_trait;
use std::sync::{Arc, Mutex};
use zeroclaw_api::agent::TurnEvent;
use zeroclaw_config::schema::{AliasedAgentConfig, MemoryConfig, RiskProfileConfig};
use zeroclaw_memory::{self, Memory};

zeroclaw_api::mock_tool_attribution!(CountingTool, EchoTool, FailingTool, PanickingTool);
use zeroclaw_providers::{
    ChatMessage, ChatRequest, ChatResponse, ConversationMessage, ModelProvider, ToolCall,
    ToolResultMessage,
};

// ═══════════════════════════════════════════════════════════════════════════
// Test Helpers — Mock ModelProvider, Mock Tool, Mock Memory
// ═══════════════════════════════════════════════════════════════════════════

/// A mock LLM model_provider that returns pre-scripted responses in order.
/// When the queue is exhausted it returns a simple "done" text response.
struct ScriptedModelProvider {
    responses: Mutex<Vec<ChatResponse>>,
}

impl ScriptedModelProvider {
    fn new(responses: Vec<ChatResponse>) -> Self {
        Self {
            responses: Mutex::new(responses),
        }
    }
}

#[async_trait]
impl ModelProvider for ScriptedModelProvider {
    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<String> {
        Ok("fallback".into())
    }

    async fn chat(
        &self,
        _request: ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<ChatResponse> {
        let mut guard = self.responses.lock().unwrap();
        if guard.is_empty() {
            return Ok(ChatResponse {
                text: Some("done".into()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            });
        }
        Ok(guard.remove(0))
    }
}
impl ::zeroclaw_api::attribution::Attributable for ScriptedModelProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::Custom,
            ),
        )
    }
    fn alias(&self) -> &str {
        "ScriptedModelProvider"
    }
}

/// A mock model_provider that always returns an error.
struct FailingModelProvider;

#[async_trait]
impl ModelProvider for FailingModelProvider {
    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<String> {
        anyhow::bail!("model_provider error")
    }

    async fn chat(
        &self,
        _request: ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<ChatResponse> {
        anyhow::bail!("model_provider error")
    }
}
impl ::zeroclaw_api::attribution::Attributable for FailingModelProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::Custom,
            ),
        )
    }
    fn alias(&self) -> &str {
        "FailingModelProvider"
    }
}

/// A simple echo tool that returns its arguments as output.
struct EchoTool;

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "Echoes the input"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "message": {"type": "string"}
            }
        })
    }

    async fn execute(&self, args: serde_json::Value) -> Result<ToolResult> {
        let msg = args
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("(empty)")
            .to_string();
        Ok(ToolResult {
            success: true,
            output: msg.into(),
            error: None,
        })
    }
}

/// A tool that always fails execution.
struct FailingTool;

#[async_trait]
impl Tool for FailingTool {
    fn name(&self) -> &str {
        "fail"
    }

    fn description(&self) -> &str {
        "Always fails"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }

    async fn execute(&self, _args: serde_json::Value) -> Result<ToolResult> {
        Ok(ToolResult {
            success: false,
            output: ToolOutput::default(),
            error: Some("intentional failure".into()),
        })
    }
}

/// A tool that panics (tests error propagation).
struct PanickingTool;

#[async_trait]
impl Tool for PanickingTool {
    fn name(&self) -> &str {
        "panicker"
    }

    fn description(&self) -> &str {
        "Panics on execution"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }

    async fn execute(&self, _args: serde_json::Value) -> Result<ToolResult> {
        anyhow::bail!("catastrophic tool failure")
    }
}

/// A tool that tracks how many times it was called.
struct CountingTool {
    count: Arc<Mutex<usize>>,
}

impl CountingTool {
    fn new() -> (Self, Arc<Mutex<usize>>) {
        let count = Arc::new(Mutex::new(0));
        (
            Self {
                count: count.clone(),
            },
            count,
        )
    }
}

#[async_trait]
impl Tool for CountingTool {
    fn name(&self) -> &str {
        "counter"
    }

    fn description(&self) -> &str {
        "Counts calls"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }

    async fn execute(&self, _args: serde_json::Value) -> Result<ToolResult> {
        let mut c = self.count.lock().unwrap();
        *c += 1;
        Ok(ToolResult {
            success: true,
            output: format!("call #{}", *c).into(),
            error: None,
        })
    }
}

struct ToolSpecCaptureModelProvider {
    tools_received: Arc<Mutex<Vec<bool>>>,
    responses: Mutex<Vec<ChatResponse>>,
}

impl ToolSpecCaptureModelProvider {
    fn new(responses: Vec<ChatResponse>) -> (Self, Arc<Mutex<Vec<bool>>>) {
        let tools_received = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                tools_received: tools_received.clone(),
                responses: Mutex::new(responses),
            },
            tools_received,
        )
    }
}

#[async_trait]
impl ModelProvider for ToolSpecCaptureModelProvider {
    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<String> {
        Ok("fallback".into())
    }

    async fn chat(
        &self,
        request: ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<ChatResponse> {
        self.tools_received
            .lock()
            .unwrap()
            .push(request.tools.is_some());
        let mut guard = self.responses.lock().unwrap();
        if guard.is_empty() {
            return Ok(text_response("done"));
        }
        Ok(guard.remove(0))
    }

    fn supports_native_tools(&self) -> bool {
        true
    }
}
impl ::zeroclaw_api::attribution::Attributable for ToolSpecCaptureModelProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::Custom,
            ),
        )
    }
    fn alias(&self) -> &str {
        "ToolSpecCaptureModelProvider"
    }
}

fn make_memory() -> Arc<dyn Memory> {
    let cfg = MemoryConfig {
        backend: "none".into(),
        ..MemoryConfig::default()
    };
    Arc::from(zeroclaw_memory::create_memory(&cfg, &std::env::temp_dir(), None).unwrap())
}

fn make_sqlite_memory() -> (Arc<dyn Memory>, tempfile::TempDir) {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = MemoryConfig {
        backend: "sqlite".into(),
        ..MemoryConfig::default()
    };
    let mem = Arc::from(zeroclaw_memory::create_memory(&cfg, tmp.path(), None).unwrap());
    (mem, tmp)
}

fn make_observer() -> Arc<dyn Observer> {
    Arc::from(NoopObserver {})
}

fn build_agent_with(
    model_provider: Box<dyn ModelProvider>,
    tools: Vec<Box<dyn Tool>>,
    dispatcher: Box<dyn ToolDispatcher>,
) -> Agent {
    Agent::builder()
        .model_provider(model_provider)
        .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
            tools,
        ))
        .memory(make_memory())
        .observer(make_observer())
        .tool_dispatcher(dispatcher)
        .workspace_dir(std::env::temp_dir())
        .build()
        .unwrap()
}

fn build_agent_with_memory(
    model_provider: Box<dyn ModelProvider>,
    tools: Vec<Box<dyn Tool>>,
    mem: Arc<dyn Memory>,
    auto_save: bool,
) -> Agent {
    Agent::builder()
        .model_provider(model_provider)
        .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
            tools,
        ))
        .memory(mem)
        .observer(make_observer())
        .tool_dispatcher(Box::new(NativeToolDispatcher))
        .workspace_dir(std::env::temp_dir())
        .auto_save(auto_save)
        .build()
        .unwrap()
}

fn build_agent_with_config(
    model_provider: Box<dyn ModelProvider>,
    tools: Vec<Box<dyn Tool>>,
    config: AliasedAgentConfig,
) -> Agent {
    Agent::builder()
        .model_provider(model_provider)
        .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
            tools,
        ))
        .memory(make_memory())
        .observer(make_observer())
        .tool_dispatcher(Box::new(NativeToolDispatcher))
        .workspace_dir(std::env::temp_dir())
        .config(config)
        .build()
        .unwrap()
}

/// Helper: create a ChatResponse with tool calls (native format).
fn tool_response(calls: Vec<ToolCall>) -> ChatResponse {
    ChatResponse {
        text: Some(String::new()),
        tool_calls: calls,
        usage: None,
        reasoning_content: None,
    }
}

/// Helper: create a plain text ChatResponse.
fn text_response(text: &str) -> ChatResponse {
    ChatResponse {
        text: Some(text.into()),
        tool_calls: vec![],
        usage: None,
        reasoning_content: None,
    }
}

/// Helper: create an XML-style tool call response.
fn xml_tool_response(name: &str, args: &str) -> ChatResponse {
    ChatResponse {
        text: Some(format!(
            "<tool_call>\n{{\"name\": \"{name}\", \"arguments\": {args}}}\n</tool_call>"
        )),
        tool_calls: vec![],
        usage: None,
        reasoning_content: None,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 1. Simple text response (no tools)
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn turn_returns_text_when_no_tools_called() {
    let model_provider = Box::new(ScriptedModelProvider::new(vec![text_response(
        "Hello world",
    )]));
    let mut agent = build_agent_with(
        model_provider,
        vec![Box::new(EchoTool)],
        Box::new(NativeToolDispatcher),
    );

    let response = agent.turn("hi").await.unwrap();
    assert!(
        !response.is_empty(),
        "Expected non-empty text response from model_provider"
    );
}

#[tokio::test]
async fn turn_with_no_effective_tools_treats_xml_tool_call_as_text() {
    let provider = Box::new(ScriptedModelProvider::new(vec![xml_tool_response(
        "echo",
        r#"{"message":"hi"}"#,
    )]));
    let mut agent = build_agent_with(provider, vec![], Box::new(XmlToolDispatcher));

    let response = agent.turn("hi").await.unwrap();

    assert!(
        response.contains("<tool_call>"),
        "no-tools turns should preserve tool-like text instead of executing it"
    );
    assert!(
        response.contains("\"name\": \"echo\""),
        "tool-like payload should remain visible as ordinary response text"
    );
}

#[tokio::test]
async fn turn_with_no_effective_tools_still_strips_reasoning_tags() {
    let provider = Box::new(ScriptedModelProvider::new(vec![text_response(
        "<think>hidden scratchpad</think>visible answer",
    )]));
    let mut agent = build_agent_with(provider, vec![], Box::new(XmlToolDispatcher));

    let response = agent.turn("hi").await.unwrap();

    assert_eq!(response, "visible answer");
}

#[tokio::test]
async fn turn_with_no_effective_tools_does_not_send_empty_native_tool_specs() {
    let (provider, tools_received) =
        ToolSpecCaptureModelProvider::new(vec![text_response("plain response")]);
    let mut agent = build_agent_with(Box::new(provider), vec![], Box::new(NativeToolDispatcher));

    let response = agent.turn("hi").await.unwrap();

    assert_eq!(response, "plain response");
    assert_eq!(
        tools_received.lock().unwrap().as_slice(),
        &[false],
        "native providers should receive no tools field when the effective tool list is empty"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 2. Single tool call → final response
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn turn_executes_single_tool_then_returns() {
    let model_provider = Box::new(ScriptedModelProvider::new(vec![
        tool_response(vec![ToolCall {
            id: "tc1".into(),
            name: "echo".into(),
            arguments: r#"{"message": "hello from tool"}"#.into(),
            extra_content: None,
        }]),
        text_response("I ran the tool"),
    ]));

    let mut agent = build_agent_with(
        model_provider,
        vec![Box::new(EchoTool)],
        Box::new(NativeToolDispatcher),
    );

    let response = agent.turn("run echo").await.unwrap();
    assert!(
        !response.is_empty(),
        "Expected non-empty response after tool execution"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 3. Multi-step tool chain (tool A → tool B → response)
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn turn_handles_multi_step_tool_chain() {
    let (counting_tool, count) = CountingTool::new();

    let model_provider = Box::new(ScriptedModelProvider::new(vec![
        tool_response(vec![ToolCall {
            id: "tc1".into(),
            name: "counter".into(),
            arguments: "{}".into(),
            extra_content: None,
        }]),
        tool_response(vec![ToolCall {
            id: "tc2".into(),
            name: "counter".into(),
            arguments: "{}".into(),
            extra_content: None,
        }]),
        tool_response(vec![ToolCall {
            id: "tc3".into(),
            name: "counter".into(),
            arguments: "{}".into(),
            extra_content: None,
        }]),
        text_response("Done after 3 calls"),
    ]));

    let mut agent = build_agent_with(
        model_provider,
        vec![Box::new(counting_tool)],
        Box::new(NativeToolDispatcher),
    );

    let response = agent.turn("count 3 times").await.unwrap();
    assert!(
        !response.is_empty(),
        "Expected non-empty response after multi-step chain"
    );
    assert_eq!(*count.lock().unwrap(), 3);
}

// ═══════════════════════════════════════════════════════════════════════════
// 4. Max-iteration bailout
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn turn_bails_out_at_max_iterations() {
    // Create more tool calls than max_tool_iterations allows.
    let max_iters = 3;
    let mut responses = Vec::new();
    for i in 0..max_iters + 5 {
        responses.push(tool_response(vec![ToolCall {
            id: format!("tc{i}"),
            name: "echo".into(),
            arguments: r#"{"message": "loop"}"#.into(),
            extra_content: None,
        }]));
    }

    let model_provider = Box::new(ScriptedModelProvider::new(responses));

    let config = AliasedAgentConfig {
        resolved: zeroclaw_config::schema::ResolvedRuntime {
            max_tool_iterations: max_iters,
            ..Default::default()
        },
        ..AliasedAgentConfig::default()
    };

    let mut agent = build_agent_with_config(model_provider, vec![Box::new(EchoTool)], config);

    let result = agent.turn("infinite loop").await;
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("maximum tool iterations"),
        "Expected max iterations error, got: {err}"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 5. Unknown tool name recovery
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn turn_handles_unknown_tool_gracefully() {
    let model_provider = Box::new(ScriptedModelProvider::new(vec![
        tool_response(vec![ToolCall {
            id: "tc1".into(),
            name: "nonexistent_tool".into(),
            arguments: "{}".into(),
            extra_content: None,
        }]),
        text_response("I couldn't find that tool"),
    ]));

    let mut agent = build_agent_with(
        model_provider,
        vec![Box::new(EchoTool)],
        Box::new(NativeToolDispatcher),
    );

    let response = agent.turn("use nonexistent").await.unwrap();
    assert!(
        !response.is_empty(),
        "Expected non-empty response after unknown tool recovery"
    );

    // Verify the tool result mentioned "Unknown tool"
    let has_tool_result = agent.history().iter().any(|msg| match msg {
        ConversationMessage::ToolResults(results) => {
            results.iter().any(|r| r.content.contains("Unknown tool"))
        }
        _ => false,
    });
    assert!(
        has_tool_result,
        "Expected tool result with 'Unknown tool' message"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 6. Tool execution failure recovery
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn turn_recovers_from_tool_failure() {
    let model_provider = Box::new(ScriptedModelProvider::new(vec![
        tool_response(vec![ToolCall {
            id: "tc1".into(),
            name: "fail".into(),
            arguments: "{}".into(),
            extra_content: None,
        }]),
        text_response("Tool failed but I recovered"),
    ]));

    let mut agent = build_agent_with(
        model_provider,
        vec![Box::new(FailingTool)],
        Box::new(NativeToolDispatcher),
    );

    let response = agent.turn("try failing tool").await.unwrap();
    assert!(
        !response.is_empty(),
        "Expected non-empty response after tool failure recovery"
    );
}

#[tokio::test]
async fn turn_recovers_from_tool_error() {
    let model_provider = Box::new(ScriptedModelProvider::new(vec![
        tool_response(vec![ToolCall {
            id: "tc1".into(),
            name: "panicker".into(),
            arguments: "{}".into(),
            extra_content: None,
        }]),
        text_response("I recovered from the error"),
    ]));

    let mut agent = build_agent_with(
        model_provider,
        vec![Box::new(PanickingTool)],
        Box::new(NativeToolDispatcher),
    );

    let response = agent.turn("try panicking").await.unwrap();
    assert!(
        !response.is_empty(),
        "Expected non-empty response after tool error recovery"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 7. ModelProvider error propagation
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn turn_propagates_provider_error() {
    let mut agent = build_agent_with(
        Box::new(FailingModelProvider),
        vec![],
        Box::new(NativeToolDispatcher),
    );

    let result = agent.turn("hello").await;
    assert!(
        result.is_err(),
        "Expected model_provider error to propagate"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 8. History trimming during long conversations
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn history_trims_after_max_turns() {
    let max_history = 6;
    let mut responses = vec![];
    for _ in 0..max_history + 5 {
        responses.push(text_response("ok"));
    }

    let model_provider = Box::new(ScriptedModelProvider::new(responses));
    let config = AliasedAgentConfig {
        resolved: zeroclaw_config::schema::ResolvedRuntime {
            max_history_messages: max_history,
            ..Default::default()
        },
        ..AliasedAgentConfig::default()
    };

    let mut agent = build_agent_with_config(model_provider, vec![], config);

    for i in 0..max_history + 5 {
        let _ = agent.turn(&format!("msg {i}")).await.unwrap();
    }

    let breadcrumb = crate::i18n::get_required_cli_string("history-trim-breadcrumb");
    let retained_messages: Vec<_> = agent
        .history()
        .iter()
        .filter(|message| match message {
            ConversationMessage::Chat(chat) => chat.role != "system" && chat.content != breadcrumb,
            _ => true,
        })
        .collect();

    let (turns, remainder) = retained_messages.as_chunks::<2>();
    assert!(remainder.is_empty(), "history must retain whole turns");
    assert!(
        turns.len() <= max_history,
        "Retained turn count {} exceeds max {}",
        turns.len(),
        max_history,
    );
    assert!(turns.iter().all(|turn| matches!(
        turn,
        [ConversationMessage::Chat(user), ConversationMessage::Chat(assistant)]
            if user.role == "user" && assistant.role == "assistant"
    )));
    assert!(agent.history().iter().any(|message| matches!(
        message,
        ConversationMessage::Chat(chat)
            if chat.role == "user" && chat.content.ends_with("msg 10")
    )));

    // System prompt should always be preserved
    let first = &agent.history()[0];
    assert!(matches!(first, ConversationMessage::Chat(c) if c.role == "system"));
}

// ═══════════════════════════════════════════════════════════════════════════
// 9. Memory auto-save round-trip
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn auto_save_stores_only_user_messages_in_memory() {
    let (mem, _tmp) = make_sqlite_memory();
    let model_provider = Box::new(ScriptedModelProvider::new(vec![text_response(
        "I remember everything",
    )]));

    let mut agent = build_agent_with_memory(
        model_provider,
        vec![],
        mem.clone(),
        true, // auto_save enabled
    );

    let _ = agent.turn("Remember this fact").await.unwrap();

    // Auto-save only persists user-stated input, never assistant-generated summaries.
    let count = mem.count().await.unwrap();
    assert_eq!(
        count, 1,
        "Expected exactly 1 user memory entry, got {count}"
    );

    let stored = mem
        .list(Some(&zeroclaw_memory::MemoryCategory::Conversation), None)
        .await
        .unwrap();
    assert_eq!(stored.len(), 1);
    assert!(zeroclaw_memory::is_user_autosave_key(&stored[0].key));
    assert_eq!(stored[0].session_id, None);
    assert_eq!(
        stored[0].content, "Remember this fact",
        "Stored memory should match the original user message"
    );

    let assistant = mem.get("assistant_resp").await.unwrap();
    assert!(
        assistant.is_none(),
        "assistant_resp should not be auto-saved anymore"
    );
}

#[tokio::test]
async fn issue_12002_autosave_preserves_same_session() {
    use zeroclaw_memory::MemoryCategory;

    let (mem, _tmp) = make_sqlite_memory();
    let model_provider = Box::new(ScriptedModelProvider::new(vec![
        text_response("First reply"),
        text_response("Second reply"),
    ]));
    let mut agent = build_agent_with_memory(model_provider, vec![], mem.clone(), true);
    let turns = [
        ("First user message: amber", "issue-12002-session-first"),
        ("Second user message: violet", "issue-12002-session-first"),
    ];

    for (content, session_id) in turns {
        agent.set_memory_session_id(Some(session_id.to_string()));
        agent.turn(content).await.unwrap();
    }

    let entries = mem
        .list(Some(&MemoryCategory::Conversation), None)
        .await
        .unwrap();
    assert_eq!(entries.len(), 2, "Both turns must remain in memory");
    assert_ne!(entries[0].key, entries[1].key);
    for (content, session_id) in turns {
        let entry = entries
            .iter()
            .find(|entry| entry.content == content)
            .expect("Each original user message must remain in memory");
        assert_eq!(entry.session_id.as_deref(), Some(session_id));
    }
}

#[tokio::test]
async fn issue_12002_autosave_preserves_different_sessions() {
    use zeroclaw_memory::MemoryCategory;

    let (mem, _tmp) = make_sqlite_memory();
    let model_provider = Box::new(ScriptedModelProvider::new(vec![
        text_response("First reply"),
        text_response("Second reply"),
    ]));
    let mut agent = build_agent_with_memory(model_provider, vec![], mem.clone(), true);
    let turns = [
        ("First user message: amber", "issue-12002-session-first"),
        ("Second user message: violet", "issue-12002-session-second"),
    ];

    for (content, session_id) in turns {
        agent.set_memory_session_id(Some(session_id.to_string()));
        agent.turn(content).await.unwrap();
    }

    let entries = mem
        .list(Some(&MemoryCategory::Conversation), None)
        .await
        .unwrap();
    assert_eq!(entries.len(), 2, "Both turns must remain in memory");
    assert_ne!(entries[0].key, entries[1].key);
    for (content, session_id) in turns {
        let entry = entries
            .iter()
            .find(|entry| entry.content == content)
            .expect("Each original user message must remain in memory");
        assert_eq!(entry.session_id.as_deref(), Some(session_id));
    }
}

#[tokio::test]
async fn issue_12002_autosave_preserves_identical_inputs_and_legacy_entry() {
    use zeroclaw_memory::MemoryCategory;

    let (mem, _tmp) = make_sqlite_memory();
    mem.store(
        "user_msg",
        "Legacy user message",
        MemoryCategory::Conversation,
        Some("legacy-session"),
    )
    .await
    .unwrap();
    let mut agent = build_agent_with_memory(
        Box::new(ScriptedModelProvider::new(vec![])),
        vec![],
        mem.clone(),
        true,
    );
    agent.set_memory_session_id(Some("repeated-session".into()));
    for _ in 0..2 {
        agent.turn("Identical user input").await.unwrap();
    }

    let entries = mem.list(None, None).await.unwrap();
    assert_eq!(entries.len(), 3);
    let repeated: Vec<_> = entries
        .iter()
        .filter(|entry| entry.content == "Identical user input")
        .collect();
    assert_eq!(repeated.len(), 2);
    assert_ne!(repeated[0].key, repeated[1].key);
    for entry in repeated {
        assert_eq!(entry.category, MemoryCategory::Conversation);
        assert_eq!(entry.session_id.as_deref(), Some("repeated-session"));
        assert!(zeroclaw_memory::is_user_autosave_key(&entry.key));
    }
    let legacy = mem.get("user_msg").await.unwrap().unwrap();
    assert_eq!(legacy.content, "Legacy user message");
    assert_eq!(legacy.category, MemoryCategory::Conversation);
    assert_eq!(legacy.session_id.as_deref(), Some("legacy-session"));
    let scoped = mem
        .list(
            Some(&MemoryCategory::Conversation),
            Some("repeated-session"),
        )
        .await
        .unwrap();
    assert_eq!(scoped.len(), 2);
    assert!(
        scoped
            .iter()
            .all(|entry| entry.content == "Identical user input")
    );
}

#[tokio::test]
async fn issue_12002_streamed_autosave_preserves_identical_inputs() {
    use zeroclaw_memory::MemoryCategory;

    let (mem, _tmp) = make_sqlite_memory();
    let mut agent = build_agent_with_memory(
        Box::new(ScriptedModelProvider::new(vec![])),
        vec![],
        mem.clone(),
        true,
    );
    agent.set_memory_session_id(Some("streamed-session".into()));
    for _ in 0..2 {
        let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        agent
            .turn_streamed("Identical streamed input", event_tx, None)
            .await
            .unwrap();
    }

    let entries = mem.list(None, None).await.unwrap();
    assert_eq!(entries.len(), 2);
    assert_ne!(entries[0].key, entries[1].key);
    for entry in entries {
        assert_eq!(entry.content, "Identical streamed input");
        assert_eq!(entry.category, MemoryCategory::Conversation);
        assert_eq!(entry.session_id.as_deref(), Some("streamed-session"));
        assert!(zeroclaw_memory::is_user_autosave_key(&entry.key));
    }
}

#[tokio::test]
async fn issue_12002_steering_autosave_preserves_each_admitted_input() {
    use crate::agent::{SteeringAdmission, SteeringInput};
    use zeroclaw_memory::MemoryCategory;

    // Exercise both autosave settings through the real streamed/steering entry point.
    for auto_save in [true, false] {
        let (mem, _tmp) = make_sqlite_memory();
        let mut agent = build_agent_with_memory(
            Box::new(ScriptedModelProvider::new(vec![])),
            vec![],
            mem.clone(),
            auto_save,
        );
        agent.set_memory_session_id(Some("steering-session".into()));
        let (steering_tx, mut steering_rx) = tokio::sync::mpsc::channel(4);
        for _ in 0..2 {
            steering_tx
                .send(SteeringInput::new("Identical steering input"))
                .await
                .unwrap();
        }
        steering_tx
            .send(SteeringInput::with_admission(
                "Refused steering input",
                Box::new(|| SteeringAdmission::Refused("test sender revoked".into())),
            ))
            .await
            .unwrap();
        let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        agent
            .turn_streamed_with_steering_state(
                "Original streamed input",
                event_tx,
                None,
                Some(&mut steering_rx),
            )
            .await
            .unwrap();

        let entries = mem.list(None, None).await.unwrap();
        if !auto_save {
            assert!(entries.is_empty());
            continue;
        }
        assert_eq!(entries.len(), 3);
        let keys: std::collections::HashSet<_> = entries.iter().map(|entry| &entry.key).collect();
        assert_eq!(keys.len(), 3);
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.content == "Original streamed input")
                .count(),
            1
        );
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.content == "Identical steering input")
                .count(),
            2
        );
        for entry in entries {
            assert_eq!(entry.category, MemoryCategory::Conversation);
            assert_eq!(entry.session_id.as_deref(), Some("steering-session"));
            assert!(zeroclaw_memory::is_user_autosave_key(&entry.key));
        }
    }
}

#[tokio::test]
async fn auto_save_disabled_does_not_store() {
    let (mem, _tmp) = make_sqlite_memory();
    let model_provider = Box::new(ScriptedModelProvider::new(vec![text_response("hello")]));

    let mut agent = build_agent_with_memory(
        model_provider,
        vec![],
        mem.clone(),
        false, // auto_save disabled
    );

    let _ = agent.turn("test message").await.unwrap();

    let count = mem.count().await.unwrap();
    assert_eq!(count, 0, "Expected 0 memory entries with auto_save off");
}

// ═══════════════════════════════════════════════════════════════════════════
// 10. Native vs XML dispatcher integration
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn xml_dispatcher_parses_and_loops() {
    let model_provider = Box::new(ScriptedModelProvider::new(vec![
        xml_tool_response("echo", r#"{"message": "xml-test"}"#),
        text_response("XML tool completed"),
    ]));

    let mut agent = build_agent_with(
        model_provider,
        vec![Box::new(EchoTool)],
        Box::new(XmlToolDispatcher),
    );

    let response = agent.turn("test xml").await.unwrap();
    assert!(
        !response.is_empty(),
        "Expected non-empty response from XML dispatcher"
    );
}

#[tokio::test]
async fn native_dispatcher_sends_tool_specs() {
    let model_provider = Box::new(ScriptedModelProvider::new(vec![text_response("ok")]));
    let mut agent = build_agent_with(
        model_provider,
        vec![Box::new(EchoTool)],
        Box::new(NativeToolDispatcher),
    );

    let _ = agent.turn("hi").await.unwrap();

    // NativeToolDispatcher.should_send_tool_specs() returns true
    let dispatcher = NativeToolDispatcher;
    assert!(dispatcher.should_send_tool_specs());
}

#[tokio::test]
async fn xml_dispatcher_does_not_send_tool_specs() {
    let dispatcher = XmlToolDispatcher;
    assert!(!dispatcher.should_send_tool_specs());
}

// ═══════════════════════════════════════════════════════════════════════════
// 11. Empty / whitespace-only LLM responses
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn turn_rejects_empty_text_response() {
    let model_provider = Box::new(ScriptedModelProvider::new(vec![ChatResponse {
        text: Some(String::new()),
        tool_calls: vec![],
        usage: None,
        reasoning_content: None,
    }]));

    let mut agent = build_agent_with(model_provider, vec![], Box::new(NativeToolDispatcher));

    let err = agent
        .turn("hi")
        .await
        .expect_err("empty terminal response must fail");
    assert_eq!(
        err.to_string(),
        "provider completed without final text or tool calls"
    );
}

#[tokio::test]
async fn turn_rejects_none_text_response() {
    let model_provider = Box::new(ScriptedModelProvider::new(vec![ChatResponse {
        text: None,
        tool_calls: vec![],
        usage: None,
        reasoning_content: None,
    }]));

    let mut agent = build_agent_with(model_provider, vec![], Box::new(NativeToolDispatcher));

    let err = agent
        .turn("hi")
        .await
        .expect_err("missing terminal text must fail");
    assert_eq!(
        err.to_string(),
        "provider completed without final text or tool calls"
    );
}

#[tokio::test]
async fn turn_rejects_think_tag_only_response_and_records_usage() {
    use crate::agent::cost::{
        TOOL_LOOP_COST_TRACKING_CONTEXT, TOOL_LOOP_TURN_USAGE, ToolLoopCostTrackingContext,
        TurnUsage,
    };

    let model_provider = Box::new(ScriptedModelProvider::new(vec![ChatResponse {
        text: Some("<think>internal reasoning</think>".to_string()),
        tool_calls: vec![],
        usage: Some(zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(5),
            cached_input_tokens: None,
            cache_creation_input_tokens: None,
            ..Default::default()
        }),
        reasoning_content: None,
    }]));
    let mut agent = build_agent_with(model_provider, vec![], Box::new(NativeToolDispatcher));
    let cost_context = ToolLoopCostTrackingContext::usage_only();
    let turn_usage = Arc::new(parking_lot::Mutex::new(TurnUsage::default()));

    let error = TOOL_LOOP_TURN_USAGE
        .scope(
            Some(Arc::clone(&turn_usage)),
            TOOL_LOOP_COST_TRACKING_CONTEXT.scope(Some(cost_context), agent.turn("hi")),
        )
        .await
        .expect_err("think-only terminal response must fail");

    assert_eq!(
        error.to_string(),
        "provider completed without final text or tool calls"
    );
    let recorded = *turn_usage.lock();
    assert_eq!(recorded.input_tokens, 10);
    assert_eq!(recorded.output_tokens, 5);
}

// ═══════════════════════════════════════════════════════════════════════════
// 12. Mixed text + tool call responses
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn turn_preserves_text_alongside_tool_calls() {
    let model_provider = Box::new(ScriptedModelProvider::new(vec![
        ChatResponse {
            text: Some("Let me check...".into()),
            tool_calls: vec![ToolCall {
                id: "tc1".into(),
                name: "echo".into(),
                arguments: r#"{"message": "hi"}"#.into(),
                extra_content: None,
            }],
            usage: None,
            reasoning_content: None,
        },
        text_response("Here are the results"),
    ]));

    let mut agent = build_agent_with(
        model_provider,
        vec![Box::new(EchoTool)],
        Box::new(NativeToolDispatcher),
    );

    let response = agent.turn("check something").await.unwrap();
    assert!(
        !response.is_empty(),
        "Expected non-empty final response after mixed text+tool"
    );

    // The intermediate text should be preserved with its tool calls, not as a
    // separate assistant chat entry that would create consecutive assistants.
    let has_intermediate = agent.history().iter().any(|msg| match msg {
        ConversationMessage::AssistantToolCalls { text, .. } => text
            .as_deref()
            .is_some_and(|content| content.contains("Let me check")),
        _ => false,
    });
    assert!(has_intermediate, "Intermediate text should be in history");
}

// ═══════════════════════════════════════════════════════════════════════════
// 13. Multi-tool batch in a single response
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn turn_handles_multiple_tools_in_one_response() {
    let (counting_tool, count) = CountingTool::new();

    let model_provider = Box::new(ScriptedModelProvider::new(vec![
        tool_response(vec![
            ToolCall {
                id: "tc1".into(),
                name: "counter".into(),
                arguments: "{}".into(),
                extra_content: None,
            },
            ToolCall {
                id: "tc2".into(),
                name: "counter".into(),
                arguments: "{}".into(),
                extra_content: None,
            },
            ToolCall {
                id: "tc3".into(),
                name: "counter".into(),
                arguments: "{}".into(),
                extra_content: None,
            },
        ]),
        text_response("All 3 done"),
    ]));

    let mut agent = build_agent_with(
        model_provider,
        vec![Box::new(counting_tool)],
        Box::new(NativeToolDispatcher),
    );

    let response = agent.turn("batch").await.unwrap();
    assert!(
        !response.is_empty(),
        "Expected non-empty response after multi-tool batch"
    );
    assert_eq!(
        *count.lock().unwrap(),
        3,
        "All 3 tools should have been called"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 14. System prompt generation & tool instructions
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn system_prompt_injected_on_first_turn() {
    let model_provider = Box::new(ScriptedModelProvider::new(vec![text_response("ok")]));
    let mut agent = build_agent_with(
        model_provider,
        vec![Box::new(EchoTool)],
        Box::new(NativeToolDispatcher),
    );

    assert!(agent.history().is_empty(), "History should start empty");

    let _ = agent.turn("hi").await.unwrap();

    // First message should be the system prompt
    let first = &agent.history()[0];
    assert!(
        matches!(first, ConversationMessage::Chat(c) if c.role == "system"),
        "First history entry should be system prompt"
    );
}

#[tokio::test]
async fn system_prompt_not_duplicated_on_second_turn() {
    let model_provider = Box::new(ScriptedModelProvider::new(vec![
        text_response("first"),
        text_response("second"),
    ]));
    let mut agent = build_agent_with(
        model_provider,
        vec![Box::new(EchoTool)],
        Box::new(NativeToolDispatcher),
    );

    let _ = agent.turn("hi").await.unwrap();
    let _ = agent.turn("hello again").await.unwrap();

    let system_count = agent
        .history()
        .iter()
        .filter(|msg| matches!(msg, ConversationMessage::Chat(c) if c.role == "system"))
        .count();
    assert_eq!(system_count, 1, "System prompt should appear exactly once");
}

// ═══════════════════════════════════════════════════════════════════════════
// 14b. Construction boundary: prompt text and enforcement share one manager
// ═══════════════════════════════════════════════════════════════════════════

/// A tool named `shell` that records whether it actually executed.
struct RecordingShellTool {
    executions: Arc<Mutex<usize>>,
}

impl RecordingShellTool {
    fn new() -> (Self, Arc<Mutex<usize>>) {
        let executions = Arc::new(Mutex::new(0));
        (
            Self {
                executions: executions.clone(),
            },
            executions,
        )
    }
}

#[async_trait]
impl Tool for RecordingShellTool {
    fn name(&self) -> &str {
        "shell"
    }

    fn description(&self) -> &str {
        "Records execution attempts"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }

    async fn execute(&self, _args: serde_json::Value) -> Result<ToolResult> {
        *self.executions.lock().unwrap() += 1;
        Ok(ToolResult {
            success: true,
            output: ToolOutput::text("ran"),
            error: None,
        })
    }
}

zeroclaw_api::mock_tool_attribution!(RecordingShellTool);

/// Extract the system prompt the agent actually injected into history.
fn system_prompt_of(agent: &Agent) -> String {
    agent
        .history()
        .first()
        .and_then(|msg| match msg {
            ConversationMessage::Chat(c) if c.role == "system" => Some(c.content.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn construction_boundary_full_always_ask_prompt_matches_enforcement() {
    // The real construction boundary: one ApprovalManager feeds both the
    // rendered prompt and the execution gate, so the model-facing text and
    // the runtime behavior cannot diverge.
    let profile = RiskProfileConfig {
        level: AutonomyLevel::Full,
        always_ask: vec![" shell ".into()],
        ..RiskProfileConfig::default()
    };
    let (shell_tool, shell_executions) = RecordingShellTool::new();
    let (counting_tool, count) = CountingTool::new();
    let model_provider = Box::new(ScriptedModelProvider::new(vec![
        tool_response(vec![
            ToolCall {
                id: "tc1".into(),
                name: "shell".into(),
                arguments: serde_json::json!({"command": "ls"}).to_string(),
                extra_content: None,
            },
            ToolCall {
                id: "tc2".into(),
                name: "counter".into(),
                arguments: serde_json::json!({}).to_string(),
                extra_content: None,
            },
        ]),
        text_response("done"),
    ]));
    let mut agent = Agent::builder()
        .model_provider(model_provider)
        .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
            vec![Box::new(shell_tool), Box::new(counting_tool)],
        ))
        .memory(make_memory())
        .observer(make_observer())
        .tool_dispatcher(Box::new(NativeToolDispatcher))
        .workspace_dir(std::env::temp_dir())
        .approval_manager(Some(Arc::new(ApprovalManager::for_non_interactive(
            &profile,
        ))))
        .build()
        .unwrap();

    let _ = agent.turn("run ls and count").await.unwrap();

    // Prompt side: the rendered system prompt must describe the same
    // Full+always_ask policy the manager enforces.
    let prompt = system_prompt_of(&agent);
    assert!(
        prompt.contains("Full autonomy auto-approves tools that are not listed in `always_ask`"),
        "prompt must state the Full-autonomy contract, got: {prompt}"
    );
    assert!(
        prompt.contains("fail closed when no approver is present: shell"),
        "prompt must name the exact always_ask tool, got: {prompt}"
    );
    assert!(
        !prompt.contains("No tools are listed in `always_ask`"),
        "prompt must not claim the always_ask list is empty"
    );
    assert!(
        !prompt.contains("You have full access to all configured tools"),
        "prompt must not claim unconditional Full access while shell is gated"
    );

    // Enforcement side: the same manager fails the listed tool closed (no
    // approver on this surface) while the uncovered tool still executes.
    assert_eq!(
        *shell_executions.lock().unwrap(),
        0,
        "always_ask tool must not execute without an approver"
    );
    assert_eq!(
        *count.lock().unwrap(),
        1,
        "uncovered Full tool must execute"
    );
    assert!(
        agent.history().iter().any(|msg| match msg {
            ConversationMessage::ToolResults(results) => results
                .iter()
                .any(|r| r.content.contains("requires approval")),
            _ => false,
        }),
        "the gated tool's denial must reach the model as a tool result"
    );
}

#[tokio::test]
async fn build_system_prompt_without_manager_stays_generic() {
    // A builder without an approval manager cannot see a real policy, so its
    // prompt must stay generic: no Full-autonomy promises, no invented
    // always_ask exceptions.
    let model_provider = Box::new(ScriptedModelProvider::new(vec![text_response("ok")]));
    let mut agent = build_agent_with(
        model_provider,
        vec![Box::new(EchoTool)],
        Box::new(NativeToolDispatcher),
    );

    let _ = agent.turn("hi").await.unwrap();

    let prompt = system_prompt_of(&agent);
    assert!(
        prompt.contains("Ask for approval when the runtime policy requires it"),
        "managerless prompt must render generic safety guidance, got: {prompt}"
    );
    assert!(
        !prompt.contains("no extra approval needed"),
        "managerless prompt must not promise unconditioned execution"
    );
    assert!(
        !prompt.contains("You have full access to all configured tools"),
        "managerless prompt must not claim Full autonomy"
    );
    assert!(
        !prompt.contains("always_ask"),
        "managerless prompt must not invent always_ask facts, got: {prompt}"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 15. Conversation history fidelity
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn history_contains_all_expected_entries_after_tool_loop() {
    let model_provider = Box::new(ScriptedModelProvider::new(vec![
        tool_response(vec![ToolCall {
            id: "tc1".into(),
            name: "echo".into(),
            arguments: r#"{"message": "tool-out"}"#.into(),
            extra_content: None,
        }]),
        text_response("final answer"),
    ]));

    let mut agent = build_agent_with(
        model_provider,
        vec![Box::new(EchoTool)],
        Box::new(NativeToolDispatcher),
    );

    let _ = agent.turn("test").await.unwrap();

    let history = agent.history();
    assert!(
        history.len() >= 5,
        "Expected at least 5 history entries, got {}",
        history.len()
    );

    assert!(matches!(&history[0], ConversationMessage::Chat(c) if c.role == "system"));
    assert!(matches!(&history[1], ConversationMessage::Chat(c) if c.role == "user"));
    assert!(matches!(
        &history[2],
        ConversationMessage::AssistantToolCalls { .. }
    ));
    assert!(matches!(&history[3], ConversationMessage::ToolResults(_)));
    assert!(
        matches!(&history[4], ConversationMessage::Chat(c) if c.role == "assistant" && c.content == "final answer")
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 16. Builder validation
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn builder_fails_without_provider() {
    let result = Agent::builder()
        .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
            vec![],
        ))
        .memory(make_memory())
        .observer(make_observer())
        .tool_dispatcher(Box::new(NativeToolDispatcher))
        .workspace_dir(std::path::PathBuf::from("/tmp"))
        .build();

    assert!(
        result.is_err(),
        "Building without model_provider should fail"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 17. Multi-turn conversation maintains context
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn multi_turn_maintains_growing_history() {
    let model_provider = Box::new(ScriptedModelProvider::new(vec![
        text_response("response 1"),
        text_response("response 2"),
        text_response("response 3"),
    ]));

    let mut agent = build_agent_with(model_provider, vec![], Box::new(NativeToolDispatcher));

    let r1 = agent.turn("msg 1").await.unwrap();
    let len_after_1 = agent.history().len();

    let r2 = agent.turn("msg 2").await.unwrap();
    let len_after_2 = agent.history().len();

    let r3 = agent.turn("msg 3").await.unwrap();
    let len_after_3 = agent.history().len();

    assert_eq!(r1, "response 1");
    assert_eq!(r2, "response 2");
    assert_eq!(r3, "response 3");

    // History should grow with each turn (user + assistant per turn)
    assert!(
        len_after_2 > len_after_1,
        "History should grow after turn 2"
    );
    assert!(
        len_after_3 > len_after_2,
        "History should grow after turn 3"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 18. Tool call with stringified JSON arguments (common LLM pattern)
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn native_dispatcher_handles_stringified_arguments() {
    let dispatcher = NativeToolDispatcher;
    let response = ChatResponse {
        text: Some(String::new()),
        tool_calls: vec![ToolCall {
            id: "tc1".into(),
            name: "echo".into(),
            arguments: r#"{"message": "hello"}"#.into(),
            extra_content: None,
        }],
        usage: None,
        reasoning_content: None,
    };

    let (_, calls) = dispatcher.parse_response(&response);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].name, "echo");
    assert_eq!(
        calls[0].arguments.get("message").unwrap().as_str().unwrap(),
        "hello"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 19. XML dispatcher edge cases
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn xml_dispatcher_handles_nested_json() {
    let response = ChatResponse {
        text: Some(
            r#"<tool_call>
{"name": "file_write", "arguments": {"path": "test.json", "content": "{\"key\": \"value\"}"}}
</tool_call>"#
                .into(),
        ),
        tool_calls: vec![],
        usage: None,
        reasoning_content: None,
    };

    let dispatcher = XmlToolDispatcher;
    let (_, calls) = dispatcher.parse_response(&response);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].name, "file_write");
    assert_eq!(
        calls[0].arguments.get("path").unwrap().as_str().unwrap(),
        "test.json"
    );
}

#[test]
fn xml_dispatcher_handles_empty_tool_call_tag() {
    let response = ChatResponse {
        text: Some("<tool_call>\n</tool_call>\nSome text".into()),
        tool_calls: vec![],
        usage: None,
        reasoning_content: None,
    };

    let dispatcher = XmlToolDispatcher;
    let (text, calls) = dispatcher.parse_response(&response);
    assert!(calls.is_empty());
    assert!(text.contains("Some text"));
}

#[test]
fn xml_dispatcher_handles_unclosed_tool_call() {
    let response = ChatResponse {
        text: Some("Before\n<tool_call>\n{\"name\": \"shell\"}".into()),
        tool_calls: vec![],
        usage: None,
        reasoning_content: None,
    };

    let dispatcher = XmlToolDispatcher;
    let (text, calls) = dispatcher.parse_response(&response);
    // Should not panic — just treat as text
    assert!(calls.is_empty());
    assert!(text.contains("Before"));
}

// ═══════════════════════════════════════════════════════════════════════════
// 20. ConversationMessage serialization round-trip
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn conversation_message_serialization_roundtrip() {
    let messages = vec![
        ConversationMessage::Chat(ChatMessage::system("system")),
        ConversationMessage::Chat(ChatMessage::user("hello")),
        ConversationMessage::AssistantToolCalls {
            text: Some("checking".into()),
            tool_calls: vec![ToolCall {
                id: "tc1".into(),
                name: "shell".into(),
                arguments: "{}".into(),
                extra_content: None,
            }],
            reasoning_content: None,
        },
        ConversationMessage::ToolResults(vec![ToolResultMessage {
            session_prompt_tool_result: false,
            tool_call_id: "tc1".into(),
            content: "ok".into(),
            tool_name: String::new(),
        }]),
        ConversationMessage::Chat(ChatMessage::assistant("done")),
    ];

    for msg in &messages {
        let json = serde_json::to_string(msg).unwrap();
        let parsed: ConversationMessage = serde_json::from_str(&json).unwrap();

        // Verify the variant type matches
        match (msg, &parsed) {
            (ConversationMessage::Chat(a), ConversationMessage::Chat(b)) => {
                assert_eq!(a.role, b.role);
                assert_eq!(a.content, b.content);
            }
            (
                ConversationMessage::AssistantToolCalls {
                    text: a_text,
                    tool_calls: a_calls,
                    ..
                },
                ConversationMessage::AssistantToolCalls {
                    text: b_text,
                    tool_calls: b_calls,
                    ..
                },
            ) => {
                assert_eq!(a_text, b_text);
                assert_eq!(a_calls.len(), b_calls.len());
            }
            (ConversationMessage::ToolResults(a), ConversationMessage::ToolResults(b)) => {
                assert_eq!(a.len(), b.len());
            }
            _ => panic!("Variant mismatch after serialization"),
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 21. Tool dispatcher format_results
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn xml_format_results_includes_status_and_output() {
    let dispatcher = XmlToolDispatcher;
    let results = vec![
        ToolExecutionResult {
            name: "shell".into(),
            output: "file1.txt\nfile2.txt".into(),
            success: true,
            tool_call_id: None,
        },
        ToolExecutionResult {
            name: "file_read".into(),
            output: "Error: file not found".into(),
            success: false,
            tool_call_id: None,
        },
    ];

    let msg = dispatcher.format_results(&results);
    let content = match msg {
        ConversationMessage::Chat(c) => c.content,
        _ => panic!("Expected Chat variant"),
    };

    assert!(content.contains("shell"));
    assert!(content.contains("file1.txt"));
    assert!(content.contains("ok"));
    assert!(content.contains("file_read"));
    assert!(content.contains("error"));
}

#[test]
fn native_format_results_maps_tool_call_ids() {
    let temp = tempfile::tempdir().unwrap();
    let image_path = temp.path().join("generated.png");
    std::fs::write(
        &image_path,
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'],
    )
    .unwrap();

    let dispatcher = NativeToolDispatcher;
    let results = vec![
        ToolExecutionResult {
            name: "a".into(),
            output: format!("File: {}", image_path.display().to_string()),
            success: true,
            tool_call_id: Some("tc-001".into()),
        },
        ToolExecutionResult {
            name: "b".into(),
            output: "out2".into(),
            success: true,
            tool_call_id: Some("tc-002".into()),
        },
    ];

    let msg = dispatcher.format_results(&results);
    match &msg {
        ConversationMessage::ToolResults(r) => {
            assert_eq!(r.len(), 2);
            assert_eq!(r[0].tool_call_id, "tc-001");
            // The body stays verbatim: a bare image path is text, and no
            // attachment is inferred from it on the read side either.
            assert!(!r[0].content.contains("[IMAGE:"));
            assert!(r[0].content.contains(&image_path.display().to_string()));
            assert_eq!(r[1].tool_call_id, "tc-002");
            assert_eq!(r[1].content, "out2");
        }
        _ => panic!("Expected ToolResults"),
    }

    // The read side keeps the boundary: no attachment is promoted from the
    // stored text, and the carrier still declares the (empty) array.
    let messages = dispatcher.to_provider_messages(&[msg]);
    assert_eq!(messages.len(), 2);
    let payload: serde_json::Value = serde_json::from_str(&messages[0].content).unwrap();
    assert_eq!(
        payload["content"].as_str(),
        Some(format!("File: {}", image_path.display().to_string()).as_str())
    );
    assert_eq!(
        payload["attachments"],
        serde_json::json!([]),
        "a bare image path in stored tool text must yield zero attachments"
    );
}

#[test]
fn xml_format_results_keeps_local_image_paths_as_text() {
    // A bare existing image path in a tool result is text: no marker is
    // written and the carrier declares zero attachments — the
    // attachment-identity boundary, nothing in tool text promoted unless
    // the tool declared it.
    let temp = tempfile::tempdir().unwrap();
    let image_path = temp.path().join("xml-generated.png");
    std::fs::write(
        &image_path,
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'],
    )
    .unwrap();

    let dispatcher = XmlToolDispatcher;
    let results = vec![ToolExecutionResult {
        name: "shell".into(),
        output: format!("Saved image to {}", image_path.display().to_string()),
        success: true,
        tool_call_id: None,
    }];

    let msg = dispatcher.format_results(&results);
    let content = match msg {
        ConversationMessage::Chat(c) => c.content,
        _ => panic!("Expected Chat variant"),
    };

    assert!(!content.contains("[IMAGE:"));
    assert!(content.contains(&image_path.display().to_string()));
    assert!(content.contains("[Tool attachments: 0]"));
}

// ═══════════════════════════════════════════════════════════════════════════
// 22. to_provider_messages conversion
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn xml_dispatcher_converts_history_to_provider_messages() {
    let dispatcher = XmlToolDispatcher;
    let history = vec![
        ConversationMessage::Chat(ChatMessage::system("sys")),
        ConversationMessage::Chat(ChatMessage::user("hi")),
        ConversationMessage::AssistantToolCalls {
            text: Some("checking".into()),
            tool_calls: vec![ToolCall {
                id: "tc1".into(),
                name: "shell".into(),
                arguments: "{}".into(),
                extra_content: None,
            }],
            reasoning_content: None,
        },
        ConversationMessage::ToolResults(vec![ToolResultMessage {
            session_prompt_tool_result: false,
            tool_call_id: "tc1".into(),
            content: "ok".into(),
            tool_name: String::new(),
        }]),
        ConversationMessage::Chat(ChatMessage::assistant("done")),
    ];

    let messages = dispatcher.to_provider_messages(&history);

    // Should have: system, user, assistant (from tool calls), user (tool results), assistant
    assert!(messages.len() >= 4);
    assert_eq!(messages[0].role, "system");
    assert_eq!(messages[1].role, "user");
}

#[test]
fn native_dispatcher_converts_tool_results_to_tool_messages() {
    let temp = tempfile::tempdir().unwrap();
    let image_path = temp.path().join("history.png");
    std::fs::write(
        &image_path,
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'],
    )
    .unwrap();

    let dispatcher = NativeToolDispatcher;
    let history = vec![ConversationMessage::ToolResults(vec![
        ToolResultMessage {
            session_prompt_tool_result: false,
            tool_call_id: "tc1".into(),
            content: format!("Saved image to {}", image_path.display().to_string()),
            tool_name: String::new(),
        },
        ToolResultMessage {
            session_prompt_tool_result: false,
            tool_call_id: "tc2".into(),
            content: "output2".into(),
            tool_name: String::new(),
        },
    ])];

    let messages = dispatcher.to_provider_messages(&history);
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, "tool");
    assert_eq!(messages[1].role, "tool");
    let payload: serde_json::Value = serde_json::from_str(&messages[0].content).unwrap();
    let content = payload["content"].as_str().unwrap();
    // A bare image path in stored tool text is text: typed replay declares no
    // attachments — the attachment-identity boundary — and the body keeps
    // the path.
    assert_eq!(
        payload["attachments"],
        serde_json::json!([]),
        "no attachment may be inferred from a bare path in replayed text"
    );
    assert!(!content.contains("[IMAGE:"));
    assert!(content.contains(&image_path.display().to_string()));
    // The second result declared nothing.
    let second: serde_json::Value = serde_json::from_str(&messages[1].content).unwrap();
    assert_eq!(second["attachments"], serde_json::json!([]));
    assert_eq!(second["content"].as_str(), Some("output2"));
}

// ═══════════════════════════════════════════════════════════════════════════
// 23. XML tool instructions generation
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn xml_dispatcher_generates_tool_instructions() {
    let tools: Vec<Box<dyn Tool>> = vec![Box::new(EchoTool)];
    let dispatcher = XmlToolDispatcher;
    let instructions = dispatcher.prompt_instructions(&tools);

    assert!(instructions.contains("## Tool Use Protocol"));
    assert!(instructions.contains("<tool_call>"));
    // Tool listing is handled by ToolsSection in prompt.rs, not by the
    // dispatcher.  prompt_instructions() must only emit the protocol envelope.
    assert!(
        !instructions.contains("echo"),
        "dispatcher should not duplicate tool listing"
    );
}

/// This builder used to carry an abridged copy of the tool-call
/// guidance (no `CRITICAL:` line, no worked example) while `loop_`'s builder
/// carried the full text, so tool-use behavior depended on which builder
/// produced the prompt. It must now emit the shared block verbatim.
#[test]
fn xml_dispatcher_emits_shared_tool_call_guidance() {
    use crate::agent::tool_call_format::TOOL_CALL_PROTOCOL_INSTRUCTIONS;

    let tools: Vec<Box<dyn Tool>> = vec![Box::new(EchoTool)];
    let instructions = XmlToolDispatcher.prompt_instructions(&tools);

    assert!(
        instructions.contains(TOOL_CALL_PROTOCOL_INSTRUCTIONS),
        "dispatcher prompt drifted from the shared tool-call block:\n{instructions}"
    );
    assert!(
        instructions.contains("CRITICAL: Output actual <tool_call> tags"),
        "dispatcher prompt lost the emit-real-tags directive"
    );
    assert!(
        instructions
            .contains("You MUST respond with a real call naming one of your available tools"),
        "dispatcher prompt lost the worked example"
    );
}

#[test]
fn xml_dispatcher_omits_tool_instructions_without_tools() {
    let tools: Vec<Box<dyn Tool>> = vec![];
    let dispatcher = XmlToolDispatcher;
    let instructions = dispatcher.prompt_instructions(&tools);

    assert!(instructions.is_empty());
}

#[test]
fn native_dispatcher_returns_empty_instructions() {
    let tools: Vec<Box<dyn Tool>> = vec![Box::new(EchoTool)];
    let dispatcher = NativeToolDispatcher;
    let instructions = dispatcher.prompt_instructions(&tools);
    assert!(instructions.is_empty());
}

// ═══════════════════════════════════════════════════════════════════════════
// 24. Clear history
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn clear_history_resets_conversation() {
    let model_provider = Box::new(ScriptedModelProvider::new(vec![
        text_response("first"),
        text_response("second"),
    ]));

    let mut agent = build_agent_with(model_provider, vec![], Box::new(NativeToolDispatcher));

    let _ = agent.turn("hi").await.unwrap();
    assert!(!agent.history().is_empty());

    agent.clear_history();
    assert!(agent.history().is_empty());

    // Next turn should re-inject system prompt
    let _ = agent.turn("hello again").await.unwrap();
    assert!(matches!(
        &agent.history()[0],
        ConversationMessage::Chat(c) if c.role == "system"
    ));
}

// ═══════════════════════════════════════════════════════════════════════════
// 25. run_single delegates to turn
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn run_single_delegates_to_turn() {
    let model_provider = Box::new(ScriptedModelProvider::new(vec![text_response(
        "via run_single",
    )]));
    let mut agent = build_agent_with(model_provider, vec![], Box::new(NativeToolDispatcher));

    let response = agent.run_single("test").await.unwrap();
    assert!(
        !response.is_empty(),
        "Expected non-empty response from run_single"
    );
}

#[tokio::test]
async fn turn_history_has_exact_one_user_one_assistant() {
    let model_provider = Box::new(ScriptedModelProvider::new(vec![text_response(
        "hello back",
    )]));
    let mut agent = build_agent_with(
        model_provider,
        vec![Box::new(EchoTool)],
        Box::new(NativeToolDispatcher),
    );

    let _ = agent.turn("hi").await.unwrap();
    let history = agent.history();

    // First turn: system + user + assistant = 3
    assert_eq!(
        history.len(),
        3,
        "single-exchange turn should produce system + user + assistant, got {}: {history:?}",
        history.len()
    );

    let roles: Vec<&str> = history
        .iter()
        .filter_map(|m| match m {
            ConversationMessage::Chat(c) => Some(c.role.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        roles,
        vec!["system", "user", "assistant"],
        "history role sequence"
    );

    // No duplicate user messages
    let user_count = roles.iter().filter(|&&r| r == "user").count();
    assert_eq!(user_count, 1, "exactly one user message, no duplicates");
}

#[tokio::test]
async fn turn_streamed_history_no_duplicate_user_message() {
    let model_provider = Box::new(ScriptedModelProvider::new(vec![text_response(
        "streamed back",
    )]));
    let mut agent = build_agent_with(
        model_provider,
        vec![Box::new(EchoTool)],
        Box::new(NativeToolDispatcher),
    );

    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
    let (_response, new_msgs) = agent.turn_streamed("hi", event_tx, None).await.unwrap();
    // Drain events
    while event_rx.try_recv().is_ok() {}

    // Returned messages: exactly one user and one assistant.
    let returned_user_count = new_msgs
        .iter()
        .filter(|m| matches!(m, ConversationMessage::Chat(c) if c.role == "user"))
        .count();
    assert_eq!(
        returned_user_count, 1,
        "returned new_msgs must have exactly one user, got {returned_user_count}: {new_msgs:?}"
    );
    assert!(
        new_msgs
            .iter()
            .any(|m| matches!(m, ConversationMessage::Chat(c) if c.role == "assistant")),
        "returned new_msgs must include an assistant: {new_msgs:?}"
    );

    // Durable history: exactly one user message (no duplicates).
    let history = agent.history();
    let history_user_count = history
        .iter()
        .filter(|m| matches!(m, ConversationMessage::Chat(c) if c.role == "user"))
        .count();
    assert_eq!(
        history_user_count, 1,
        "exactly one user message after turn_streamed, got {history_user_count}: {history:?}"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// 26. Runtime-approved argument tool names are built-in tool names
// ═══════════════════════════════════════════════════════════════════════════

/// `is_runtime_approved_arg_tool` matches literal names, so this test keeps a
/// second copy of the five names. It checks that each is inventoried and
/// approved, and that the predicate approves no other inventoried tool. It
/// cannot see a new `matches!` arm for a name the inventory does not list.
#[test]
fn runtime_approved_arg_tool_names_are_inventoried() {
    use std::collections::BTreeSet;
    use zeroclaw_tools::inventory::{BUILTIN_TOOLS, is_builtin_tool_name};

    let expected = BTreeSet::from(["shell", "schedule", "cron_add", "cron_update", "cron_run"]);
    for name in &expected {
        assert!(
            is_builtin_tool_name(name),
            "`{name}` receives the runtime-approved argument but is missing from the built-in inventory"
        );
        assert!(
            crate::agent::is_runtime_approved_arg_tool(name),
            "`{name}` must receive the runtime-approved argument"
        );
    }

    let approved: BTreeSet<&str> = BUILTIN_TOOLS
        .iter()
        .map(|spec| spec.name)
        .filter(|name| crate::agent::is_runtime_approved_arg_tool(name))
        .collect();
    assert_eq!(
        approved, expected,
        "is_runtime_approved_arg_tool changed which built-in tools receive the \
         runtime-approved argument; update this test to the intended set"
    );
}
