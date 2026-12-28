//! Interactive user prompting tool for cross-channel confirmations.

use async_trait::async_trait;
use parking_lot::RwLock;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use zeroclaw_api::channel::{AskOutcome, Channel, ChannelMessage, SendMessage};
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult};
use zeroclaw_config::policy::SecurityPolicy;
use zeroclaw_config::policy::ToolOperation;

/// Shared handle giving tools late-bound access to the live channel map.
pub type ChannelMapHandle = Arc<RwLock<HashMap<String, Arc<dyn Channel>>>>;

/// Default timeout in seconds when waiting for a user response.
const DEFAULT_TIMEOUT_SECS: u64 = 300;

/// Agent-callable tool for sending a question to a user and waiting for their response.
pub struct AskUserTool {
    security: Arc<SecurityPolicy>,
    channels: ChannelMapHandle,
}

impl AskUserTool {
    /// Create a new ask_user tool using the given channel map.
    pub fn new(security: Arc<SecurityPolicy>, channels: ChannelMapHandle) -> Self {
        Self { security, channels }
    }
}

/// Format a question with optional choices for display.
fn format_question(question: &str, choices: Option<&[String]>) -> String {
    let mut lines = Vec::new();
    lines.push(format!("**{question}**"));

    if let Some(choices) = choices {
        lines.push(String::new());
        for (i, choice) in choices.iter().enumerate() {
            lines.push(format!("{}. {choice}", i + 1));
        }
        lines.push(String::new());
        lines.push("_Reply with a number or type your answer._".to_string());
    }

    lines.join("\n")
}

/// Ask through [`Channel::request_answer`] and report the outcome as a tool
/// result. `ask_user` and `escalate_to_human` share this mapping; each passes
/// its own text for a dismissal.
pub(crate) async fn answer_through_request(
    channel: &dyn Channel,
    channel_name: &str,
    question: &str,
    choices: &[String],
    timeout_secs: u64,
    dismissed: String,
) -> ToolResult {
    let timeout = std::time::Duration::from_secs(timeout_secs);
    let answer = match channel.request_answer(question, choices, timeout).await {
        Ok(AskOutcome::Answered(text)) => text,
        Ok(AskOutcome::Dismissed) => dismissed,
        Err(e) if e.is::<tokio::time::error::Elapsed>() => {
            return ToolResult {
                success: false,
                output: "TIMEOUT".to_string().into(),
                error: Some(format!(
                    "No response received within {timeout_secs} seconds"
                )),
            };
        }
        Err(e) => {
            return ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!(
                    "Failed to ask question on channel '{channel_name}': {e}"
                )),
            };
        }
    };
    ToolResult {
        success: true,
        output: answer.into(),
        error: None,
    }
}

#[async_trait]
impl Tool for AskUserTool {
    fn name(&self) -> &str {
        "ask_user"
    }

    fn description(&self) -> &str {
        "Ask the user a question and wait for their response. \
         Sends the question to a messaging channel and blocks until the user replies \
         or the timeout expires. Optionally provide choices for structured responses."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "question": {
                    "type": "string",
                    "description": "The question to ask the user"
                },
                "choices": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional list of choices (renders as buttons on Telegram, numbered list on CLI)"
                },
                "timeout_secs": {
                    "type": "integer",
                    "description": "Seconds to wait for a response (default: 300)"
                },
                "channel": {
                    "type": "string",
                    "description": "Target channel name. Defaults to the first available channel if omitted."
                }
            },
            "required": ["question"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        // Security gate: Act operation
        if let Err(e) = self
            .security
            .enforce_tool_operation(ToolOperation::Act, "ask_user")
        {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!("Action blocked: {e}")),
            });
        }

        // Parse required params
        let question = args
            .get("question")
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"param": "question"})),
                    "ask_user: missing question parameter"
                );
                anyhow::Error::msg("Missing 'question' parameter")
            })?
            .to_string();

        let choices: Option<Vec<String>> = args.get("choices").and_then(|v| {
            v.as_array().map(|arr| {
                arr.iter()
                    .filter_map(|item| item.as_str().map(|s| s.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
        });

        // A value like "60" must not fall back to the default wait, or the
        // tool blocks for minutes longer than the caller asked for.
        let timeout_secs = match args.get("timeout_secs") {
            None | Some(serde_json::Value::Null) => DEFAULT_TIMEOUT_SECS,
            Some(raw) => match raw.as_u64() {
                Some(value) => value,
                None => {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(crate::i18n::get_required_tool_string(
                            "tool-ask-user-timeout-secs-argument",
                        )),
                    });
                }
            },
        };

        let requested_channel = args
            .get("channel")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string());

        // Resolve channel from handle — block-scoped to drop the RwLock guard
        // before any `.await` (parking_lot guards are !Send).
        let (channel_name, channel): (String, Arc<dyn Channel>) = {
            let channels = self.channels.read();
            if channels.is_empty() {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some("No channels available yet (channels not initialized)".to_string()),
                });
            }
            if let Some(ref name) = requested_channel {
                let ch = channels.get(name.as_str()).cloned().ok_or_else(|| {
                    let available = channels.keys().cloned().collect::<Vec<_>>().join(", ");
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "channel_requested": name,
                                "available": &available,
                            })),
                        "ask_user: requested channel not found"
                    );
                    anyhow::Error::msg(format!(
                        "Channel '{name}' not found. Available: {available}"
                    ))
                })?;
                (name.clone(), ch)
            } else {
                let (name, ch) = channels.iter().next().ok_or_else(|| {
                    ::zeroclaw_log::record!(
                        ERROR,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({"missing": "channels"})),
                        "ask_user: no channels configured"
                    );
                    anyhow::Error::msg("No channels available. Configure at least one channel.")
                })?;
                (name.clone(), ch.clone())
            }
        };

        if channel.supports_request_answer() {
            return Ok(answer_through_request(
                channel.as_ref(),
                &channel_name,
                &question,
                choices.as_deref().unwrap_or_default(),
                timeout_secs,
                crate::i18n::get_required_tool_string("tool-ask-user-result-dismissed"),
            )
            .await);
        }

        let timeout = std::time::Duration::from_secs(timeout_secs);

        // Prefer the channel's native structured-choice flow when choices are
        // present (e.g. ACP `session/request_permission` / `elicitation/create`,
        // Telegram inline keyboard).
        //
        // `Ok(None)` is overloaded on the Channel trait:
        //   - default impl / no native UI → "caller should fall back to send+listen"
        //   - ACP/RPC after Decline|Cancel → also `Ok(None)`
        // Only free-form-capable channels may take the send+listen fallback.
        // Structured-only channels (ACP, RPC Code tab) must return at once:
        // their `listen` never delivers a reply, so fallthrough either hangs
        // until timeout or returns a misleading "channel closed" error. There
        // `Ok(None)` means the prompt was shown and then closed without a
        // choice (the user dismissed it, or the client withdrew it), which is
        // an answer, not a tool failure: report it as a successful "no answer"
        // so the card does not show an error and the agent is not told to
        // retry. A structured-only channel that cannot draw a choice prompt at
        // all (the web dashboard, for now) must return `Err` instead, so a
        // question nobody saw is never reported as dismissed.
        if let Some(ref choices_vec) = choices
            && !choices_vec.is_empty()
        {
            match channel
                .request_choice(&question, choices_vec, timeout)
                .await
            {
                Ok(Some(answer)) => {
                    return Ok(ToolResult {
                        success: true,
                        output: answer.into(),
                        error: None,
                    });
                }
                Ok(None) if channel.supports_free_form_ask() => {
                    /* fall through to send+listen */
                }
                Ok(None) => {
                    return Ok(ToolResult {
                        success: true,
                        output: crate::i18n::get_required_tool_string(
                            "tool-ask-user-result-dismissed",
                        )
                        .into(),
                        error: None,
                    });
                }
                Err(e) => {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(format!(
                            "Failed to ask question on channel '{channel_name}': {e}"
                        )),
                    });
                }
            }
        } else if !channel.supports_free_form_ask() {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!(
                    "Channel '{channel_name}' requires `choices` for ask_user \
                     (free-form questions await ACP elicitation Phase 2)"
                )),
            });
        }

        // Format and send the question
        let text = format_question(&question, choices.as_deref());
        let msg = SendMessage::new(&text, "").with_inline_attachments(false);
        if let Err(e) = channel.send(&msg).await {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!(
                    "Failed to send question to channel '{channel_name}': {e}"
                )),
            });
        }

        // Listen for user response with timeout
        let (tx, mut rx) = tokio::sync::mpsc::channel::<ChannelMessage>(1);

        // Spawn a listener task on the channel
        let listen_channel = Arc::clone(&channel);
        let listen_handle = zeroclaw_spawn::spawn!(async move { listen_channel.listen(tx).await });

        let response = tokio::time::timeout(timeout, rx.recv()).await;

        // Abort the listener once we have a response or timeout
        listen_handle.abort();

        match response {
            Ok(Some(msg)) => Ok(ToolResult {
                success: true,
                output: msg.content.into(),
                error: None,
            }),
            Ok(None) => Ok(ToolResult {
                success: false,
                output: "TIMEOUT".to_string().into(),
                error: Some("Channel closed before receiving a response".to_string()),
            }),
            Err(_) => Ok(ToolResult {
                success: false,
                output: "TIMEOUT".to_string().into(),
                error: Some(format!(
                    "No response received within {timeout_secs} seconds"
                )),
            }),
        }
    }
}

/// Channel stub that keeps every message as it was sent, shared with the
/// escalate and poll tests.
#[cfg(test)]
pub(crate) mod message_stub {
    use super::*;

    /// Accepts every send and answers `listen` with one reply.
    pub(crate) struct MessageRecorder {
        pub(crate) sent: Arc<RwLock<Vec<SendMessage>>>,
    }

    impl MessageRecorder {
        pub(crate) fn new() -> Self {
            Self {
                sent: Arc::new(RwLock::new(Vec::new())),
            }
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for MessageRecorder {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Channel(
                ::zeroclaw_api::attribution::ChannelKind::Webhook,
            )
        }
        fn alias(&self) -> &str {
            "test"
        }
    }

    #[async_trait]
    impl Channel for MessageRecorder {
        fn name(&self) -> &str {
            "recorder"
        }

        async fn send(&self, message: &SendMessage) -> anyhow::Result<()> {
            self.sent.write().push(message.clone());
            Ok(())
        }

        async fn listen(
            &self,
            tx: tokio::sync::mpsc::Sender<ChannelMessage>,
        ) -> anyhow::Result<()> {
            let reply = ChannelMessage {
                content: "noted".to_string(),
                ..Default::default()
            };
            let _ = tx.send(reply).await;
            Ok(())
        }
    }
}

/// Channel stub for the `request_answer` path, shared with the escalate tests.
#[cfg(test)]
pub(crate) mod answer_stub {
    use super::*;

    #[derive(Clone, Copy)]
    pub(crate) enum Script {
        Answer(&'static str),
        Dismiss,
        TimeOut,
        Fail(&'static str),
    }

    /// Records every call in `log` as `<name>:<method>`, in order.
    pub(crate) struct AnswerChannel {
        pub(crate) name: &'static str,
        pub(crate) script: Script,
        pub(crate) log: Arc<RwLock<Vec<String>>>,
    }

    impl AnswerChannel {
        fn record(&self, call: &str) {
            self.log.write().push(format!("{}:{call}", self.name));
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for AnswerChannel {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Channel(
                ::zeroclaw_api::attribution::ChannelKind::Webhook,
            )
        }
        fn alias(&self) -> &str {
            "test"
        }
    }

    #[async_trait]
    impl Channel for AnswerChannel {
        fn name(&self) -> &str {
            self.name
        }

        async fn send(&self, _message: &SendMessage) -> anyhow::Result<()> {
            self.record("send");
            Ok(())
        }

        async fn listen(
            &self,
            _tx: tokio::sync::mpsc::Sender<ChannelMessage>,
        ) -> anyhow::Result<()> {
            self.record("listen");
            Ok(())
        }

        async fn request_choice(
            &self,
            _question: &str,
            _choices: &[String],
            _timeout: std::time::Duration,
        ) -> anyhow::Result<Option<String>> {
            self.record("request_choice");
            Ok(None)
        }

        fn supports_request_answer(&self) -> bool {
            true
        }

        async fn request_answer(
            &self,
            question: &str,
            choices: &[String],
            timeout: std::time::Duration,
        ) -> anyhow::Result<AskOutcome> {
            self.record(&format!(
                "ask[{question}][{}][{}]",
                choices.join(","),
                timeout.as_secs()
            ));
            match self.script {
                Script::Answer(text) => Ok(AskOutcome::Answered(text.to_string())),
                Script::Dismiss => Ok(AskOutcome::Dismissed),
                Script::TimeOut => Err(tokio::time::timeout(
                    std::time::Duration::ZERO,
                    std::future::pending::<()>(),
                )
                .await
                .expect_err("a pending future always elapses")
                .into()),
                Script::Fail(reason) => Err(anyhow::Error::msg(reason)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stub channel that records sent messages but never produces incoming messages.
    struct SilentChannel {
        channel_name: String,
        sent: Arc<RwLock<Vec<String>>>,
    }

    impl SilentChannel {
        fn new(name: &str) -> Self {
            Self {
                channel_name: name.to_string(),
                sent: Arc::new(RwLock::new(Vec::new())),
            }
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for SilentChannel {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Channel(
                ::zeroclaw_api::attribution::ChannelKind::Webhook,
            )
        }
        fn alias(&self) -> &str {
            "test"
        }
    }

    #[async_trait]
    impl Channel for SilentChannel {
        fn name(&self) -> &str {
            &self.channel_name
        }

        async fn send(&self, message: &SendMessage) -> anyhow::Result<()> {
            self.sent.write().push(message.content.clone());
            Ok(())
        }

        async fn listen(
            &self,
            _tx: tokio::sync::mpsc::Sender<ChannelMessage>,
        ) -> anyhow::Result<()> {
            // Never sends anything — simulates no user response
            tokio::time::sleep(std::time::Duration::from_secs(600)).await;
            Ok(())
        }
    }

    /// A stub channel that immediately responds with a canned message.
    struct RespondingChannel {
        channel_name: String,
        response: String,
        sent: Arc<RwLock<Vec<String>>>,
    }

    impl RespondingChannel {
        fn new(name: &str, response: &str) -> Self {
            Self {
                channel_name: name.to_string(),
                response: response.to_string(),
                sent: Arc::new(RwLock::new(Vec::new())),
            }
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for RespondingChannel {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Channel(
                ::zeroclaw_api::attribution::ChannelKind::Webhook,
            )
        }
        fn alias(&self) -> &str {
            "test"
        }
    }

    #[async_trait]
    impl Channel for RespondingChannel {
        fn name(&self) -> &str {
            &self.channel_name
        }

        async fn send(&self, message: &SendMessage) -> anyhow::Result<()> {
            self.sent.write().push(message.content.clone());
            Ok(())
        }

        async fn listen(
            &self,
            tx: tokio::sync::mpsc::Sender<ChannelMessage>,
        ) -> anyhow::Result<()> {
            let msg = ChannelMessage {
                id: "resp_1".to_string(),
                sender: "user".to_string(),
                reply_target: "user".to_string(),
                content: self.response.clone(),
                channel: self.channel_name.clone(),
                channel_alias: None,
                timestamp: 1000,
                thread_ts: None,
                interruption_scope_id: None,
                attachments: vec![],
                subject: None,

                ..Default::default()
            };
            let _ = tx.send(msg).await;
            Ok(())
        }
    }

    fn make_tool_with_channels(channels: Vec<(&str, Arc<dyn Channel>)>) -> AskUserTool {
        let handle = Arc::new(RwLock::new(HashMap::new()));
        {
            let mut map = handle.write();
            for (name, ch) in channels {
                map.insert(name.to_string(), ch);
            }
        }
        AskUserTool::new(Arc::new(SecurityPolicy::default()), handle)
    }

    // ── Metadata tests ──

    #[test]
    fn tool_name_and_description() {
        let tool = AskUserTool::new(
            Arc::new(SecurityPolicy::default()),
            Arc::new(RwLock::new(HashMap::new())),
        );
        assert_eq!(tool.name(), "ask_user");
        assert!(!tool.description().is_empty());
        assert!(tool.description().contains("question"));
    }

    #[test]
    fn parameter_schema_validation() {
        let tool = AskUserTool::new(
            Arc::new(SecurityPolicy::default()),
            Arc::new(RwLock::new(HashMap::new())),
        );
        let schema = tool.parameters_schema();
        assert_eq!(schema["type"], "object");
        assert!(schema["properties"]["question"].is_object());
        assert!(schema["properties"]["choices"].is_object());
        assert!(schema["properties"]["timeout_secs"].is_object());
        assert!(schema["properties"]["channel"].is_object());
        let required = schema["required"].as_array().unwrap();
        assert!(required.iter().any(|v| v == "question"));
        // choices, timeout_secs, channel are optional
        assert!(!required.iter().any(|v| v == "choices"));
        assert!(!required.iter().any(|v| v == "timeout_secs"));
        assert!(!required.iter().any(|v| v == "channel"));
    }

    #[test]
    fn spec_matches_metadata() {
        let tool = AskUserTool::new(
            Arc::new(SecurityPolicy::default()),
            Arc::new(RwLock::new(HashMap::new())),
        );
        let spec = tool.spec();
        assert_eq!(spec.name, "ask_user");
        assert_eq!(spec.description, tool.description());
        assert!(spec.parameters["required"].is_array());
    }

    // ── Outgoing message tests ──

    /// The question and its choices are text written by the model, so a file
    /// marker or a bare path in them must reach the channel as text.
    #[tokio::test]
    async fn question_is_sent_as_text_without_inline_attachments() {
        for (args, written) in [
            (json!({ "question": "Is [FILE:/x] right?" }), "[FILE:/x]"),
            (json!({ "question": "out/report.pdf" }), "out/report.pdf"),
            (
                json!({ "question": "Which one?", "choices": ["[IMAGE:a.png]", "none"] }),
                "[IMAGE:a.png]",
            ),
        ] {
            let channel = Arc::new(message_stub::MessageRecorder::new());
            let sent = Arc::clone(&channel.sent);
            let tool = make_tool_with_channels(vec![("recorder", channel)]);

            let result = tool.execute(args).await.unwrap();

            assert!(result.success, "{written}: {:?}", result.error);
            let sent = sent.read();
            assert_eq!(sent.len(), 1, "{written}");
            assert!(sent[0].content.contains(written), "{}", sent[0].content);
            assert!(sent[0].attachments.is_empty(), "{written}");
            assert!(!sent[0].inline_attachments, "{written}");
        }
    }

    // ── Format question tests ──

    #[test]
    fn format_question_without_choices() {
        let text = format_question("Are you sure?", None);
        assert!(text.contains("Are you sure?"));
        assert!(!text.contains("1."));
    }

    #[test]
    fn format_question_with_choices() {
        let choices = vec!["Yes".to_string(), "No".to_string(), "Maybe".to_string()];
        let text = format_question("Continue?", Some(&choices));
        assert!(text.contains("Continue?"));
        assert!(text.contains("1. Yes"));
        assert!(text.contains("2. No"));
        assert!(text.contains("3. Maybe"));
        assert!(text.contains("Reply with a number"));
    }

    // ── Execute tests ──

    #[tokio::test]
    async fn execute_rejects_missing_question() {
        let tool = make_tool_with_channels(vec![(
            "test",
            Arc::new(SilentChannel::new("test")) as Arc<dyn Channel>,
        )]);
        let result = tool.execute(json!({})).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn execute_rejects_empty_question() {
        let tool = make_tool_with_channels(vec![(
            "test",
            Arc::new(SilentChannel::new("test")) as Arc<dyn Channel>,
        )]);
        let result = tool.execute(json!({ "question": "  " })).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn empty_channels_returns_not_initialized() {
        let tool = AskUserTool::new(
            Arc::new(SecurityPolicy::default()),
            Arc::new(RwLock::new(HashMap::new())),
        );
        let result = tool.execute(json!({ "question": "Hello?" })).await.unwrap();
        assert!(!result.success);
        assert!(result.error.as_deref().unwrap().contains("not initialized"));
    }

    #[tokio::test]
    async fn unknown_channel_returns_error() {
        let tool = make_tool_with_channels(vec![(
            "slack",
            Arc::new(SilentChannel::new("slack")) as Arc<dyn Channel>,
        )]);
        let result = tool
            .execute(json!({ "question": "Hello?", "channel": "nonexistent" }))
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn timeout_returns_timeout_output() {
        let tool = make_tool_with_channels(vec![(
            "test",
            Arc::new(SilentChannel::new("test")) as Arc<dyn Channel>,
        )]);
        let result = tool
            .execute(json!({
                "question": "Confirm?",
                "timeout_secs": 1
            }))
            .await
            .unwrap();
        assert!(!result.success);
        assert_eq!(result.output, "TIMEOUT");
        assert!(result.error.as_deref().unwrap().contains("1 seconds"));
    }

    #[tokio::test]
    async fn successful_response_flow() {
        let tool = make_tool_with_channels(vec![(
            "test",
            Arc::new(RespondingChannel::new("test", "Yes, proceed!")) as Arc<dyn Channel>,
        )]);
        let result = tool
            .execute(json!({
                "question": "Should we deploy?",
                "timeout_secs": 5
            }))
            .await
            .unwrap();
        assert!(result.success, "error: {:?}", result.error);
        assert_eq!(result.output, "Yes, proceed!");
        assert!(result.error.is_none());
    }

    #[tokio::test]
    async fn successful_response_with_choices() {
        let tool = make_tool_with_channels(vec![(
            "telegram",
            Arc::new(RespondingChannel::new("telegram", "2")) as Arc<dyn Channel>,
        )]);
        let result = tool
            .execute(json!({
                "question": "Pick an option",
                "choices": ["Option A", "Option B"],
                "channel": "telegram",
                "timeout_secs": 5
            }))
            .await
            .unwrap();
        assert!(result.success, "error: {:?}", result.error);
        assert_eq!(result.output, "2");
    }

    #[tokio::test]
    async fn channel_map_handle_allows_late_binding() {
        let handle = Arc::new(RwLock::new(HashMap::new()));
        let tool = AskUserTool::new(Arc::new(SecurityPolicy::default()), handle.clone());

        // Initially empty — tool reports not initialized
        let result = tool.execute(json!({ "question": "Hello?" })).await.unwrap();
        assert!(!result.success);

        // Populate via the shared handle
        {
            let mut map = handle.write();
            map.insert(
                "cli".to_string(),
                Arc::new(RespondingChannel::new("cli", "ok")) as Arc<dyn Channel>,
            );
        }

        // Now the tool can route to the channel
        let result = tool
            .execute(json!({ "question": "Hello?", "timeout_secs": 5 }))
            .await
            .unwrap();
        assert!(result.success);
        assert_eq!(result.output, "ok");
    }

    /// ACP/RPC-shaped channel: structured `request_choice` returns `Ok(None)`
    /// (user cancelled/declined, or no form capability), free-form is unsupported,
    /// and `listen` exits immediately without delivering a message. Falling
    /// through to send+listen would hang until `timeout_secs`.
    struct StructuredOnlyChannel {
        channel_name: String,
        choice_result: parking_lot::Mutex<Option<Result<Option<String>, String>>>,
        listen_called: parking_lot::Mutex<bool>,
    }

    impl StructuredOnlyChannel {
        fn new(name: &str, choice_result: Result<Option<String>, String>) -> Self {
            Self {
                channel_name: name.to_string(),
                choice_result: parking_lot::Mutex::new(Some(choice_result)),
                listen_called: parking_lot::Mutex::new(false),
            }
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for StructuredOnlyChannel {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Channel(
                ::zeroclaw_api::attribution::ChannelKind::AcpChannel,
            )
        }
        fn alias(&self) -> &str {
            "test"
        }
    }

    #[async_trait]
    impl Channel for StructuredOnlyChannel {
        fn name(&self) -> &str {
            &self.channel_name
        }

        async fn send(&self, _message: &SendMessage) -> anyhow::Result<()> {
            Ok(())
        }

        async fn listen(
            &self,
            _tx: tokio::sync::mpsc::Sender<ChannelMessage>,
        ) -> anyhow::Result<()> {
            *self.listen_called.lock() = true;
            // Mirrors RpcApprovalChannel / AcpChannel: listen ends without a
            // message. If ask_user falls through here, rx.recv() hangs.
            Ok(())
        }

        fn supports_free_form_ask(&self) -> bool {
            false
        }

        async fn request_choice(
            &self,
            _question: &str,
            _choices: &[String],
            _timeout: std::time::Duration,
        ) -> anyhow::Result<Option<String>> {
            match self.choice_result.lock().take() {
                Some(Ok(v)) => Ok(v),
                Some(Err(e)) => Err(anyhow::Error::msg(e)),
                None => Ok(None),
            }
        }
    }

    #[tokio::test]
    async fn request_choice_some_on_structured_only_channel_returns_selected_answer() {
        let ch = Arc::new(StructuredOnlyChannel::new("rpc", Ok(Some("Yes".into()))));
        let tool = make_tool_with_channels(vec![("rpc", Arc::clone(&ch) as Arc<dyn Channel>)]);

        let result = tool
            .execute(json!({
                "question": "Continue?",
                "choices": ["Yes", "No"]
            }))
            .await
            .unwrap();

        assert!(result.success, "error: {:?}", result.error);
        assert!(result.error.is_none());
        assert_eq!(result.output, "Yes");
        assert!(!*ch.listen_called.lock());
    }

    #[tokio::test]
    async fn request_choice_error_on_structured_only_channel_remains_failure() {
        let ch = Arc::new(StructuredOnlyChannel::new(
            "rpc",
            Err("RPC elicitation/create timed out".into()),
        ));
        let tool = make_tool_with_channels(vec![("rpc", Arc::clone(&ch) as Arc<dyn Channel>)]);

        let result = tool
            .execute(json!({
                "question": "Continue?",
                "choices": ["Yes", "No"]
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert_eq!(result.output, "");
        assert_eq!(
            result.error.as_deref(),
            Some("Failed to ask question on channel 'rpc': RPC elicitation/create timed out")
        );
        assert!(!*ch.listen_called.lock());
    }

    #[tokio::test]
    async fn request_choice_none_on_structured_only_channel_returns_dismissed_at_once() {
        // Regression: Ok(None) from request_choice used to fall through to
        // send+listen. On ACP/RPC channels listen never delivers a reply, so
        // the tool hung until timeout (default 300s) and the session had to
        // be cancelled manually. Then it returned a tool error telling the
        // agent to retry; a dismissal is the user's answer, not a failure.
        let ch = Arc::new(StructuredOnlyChannel::new("rpc", Ok(None)));
        let tool = make_tool_with_channels(vec![("rpc", Arc::clone(&ch) as Arc<dyn Channel>)]);

        let started = std::time::Instant::now();
        let result = tool
            .execute(json!({
                "question": "How should users set a name?",
                "choices": ["Slash only", "Slash + picker", "Something else"],
                "timeout_secs": 30
            }))
            .await
            .unwrap();
        let elapsed = started.elapsed();

        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "must return at once, not wait on listen; elapsed={elapsed:?}"
        );
        assert!(
            result.success,
            "a dismissal is not a tool failure: {:?}",
            result.error
        );
        assert!(result.error.is_none());
        assert_eq!(
            result.output,
            "DISMISSED: the question was closed without a choice."
        );
        assert!(
            !*ch.listen_called.lock(),
            "must not fall through to listen on a structured-only channel"
        );
    }

    // ── request_answer channels ──

    async fn ask_through_stub(
        script: answer_stub::Script,
        args: serde_json::Value,
    ) -> (ToolResult, Vec<String>) {
        let log = Arc::new(RwLock::new(Vec::new()));
        let channel: Arc<dyn Channel> = Arc::new(answer_stub::AnswerChannel {
            name: "wss",
            script,
            log: Arc::clone(&log),
        });
        let tool = make_tool_with_channels(vec![("wss", channel)]);
        let result = tool.execute(args).await.unwrap();
        let calls = log.read().clone();
        (result, calls)
    }

    #[tokio::test]
    async fn request_answer_handles_free_form_questions() {
        let (result, calls) = ask_through_stub(
            answer_stub::Script::Answer("blue"),
            json!({"question": "Colour?", "timeout_secs": 7}),
        )
        .await;

        assert!(result.success, "error: {:?}", result.error);
        assert_eq!(result.output, "blue");
        assert_eq!(
            calls,
            ["wss:ask[Colour?][][7]"],
            "no send, listen or choice"
        );
    }

    #[tokio::test]
    async fn request_answer_handles_choice_questions() {
        let (result, calls) = ask_through_stub(
            answer_stub::Script::Answer("No"),
            json!({"question": "Continue?", "choices": ["Yes", "No"]}),
        )
        .await;

        assert!(result.success, "error: {:?}", result.error);
        assert_eq!(result.output, "No");
        assert_eq!(calls, ["wss:ask[Continue?][Yes,No][300]"]);
    }

    #[tokio::test]
    async fn request_answer_dismissal_is_a_successful_result() {
        let (result, _) =
            ask_through_stub(answer_stub::Script::Dismiss, json!({"question": "Colour?"})).await;

        assert!(result.success, "error: {:?}", result.error);
        assert!(result.error.is_none());
        assert_eq!(
            result.output,
            "DISMISSED: the question was closed without a choice."
        );
    }

    #[tokio::test]
    async fn non_integer_timeout_is_rejected_before_asking() {
        for timeout in [json!("7"), json!(7.5), json!(-1)] {
            let (result, calls) = ask_through_stub(
                answer_stub::Script::Answer("blue"),
                json!({"question": "Colour?", "timeout_secs": timeout}),
            )
            .await;

            assert!(!result.success, "timeout_secs {timeout} was accepted");
            assert_eq!(
                result.error.as_deref(),
                Some("'timeout_secs' must be a non-negative whole number of seconds")
            );
            assert!(calls.is_empty(), "nothing is asked: {calls:?}");
        }

        let (result, calls) = ask_through_stub(
            answer_stub::Script::Answer("blue"),
            json!({"question": "Colour?", "timeout_secs": null}),
        )
        .await;
        assert!(result.success, "error: {:?}", result.error);
        assert_eq!(calls, ["wss:ask[Colour?][][300]"]);
    }

    #[tokio::test]
    async fn request_answer_timeout_keeps_the_timeout_output() {
        let (result, _) = ask_through_stub(
            answer_stub::Script::TimeOut,
            json!({"question": "Colour?", "timeout_secs": 9}),
        )
        .await;

        assert!(!result.success);
        assert_eq!(result.output, "TIMEOUT");
        assert_eq!(
            result.error.as_deref(),
            Some("No response received within 9 seconds")
        );
    }

    #[tokio::test]
    async fn request_answer_error_names_the_channel() {
        let (result, _) = ask_through_stub(
            answer_stub::Script::Fail("the client went away"),
            json!({"question": "Colour?"}),
        )
        .await;

        assert!(!result.success);
        assert_eq!(result.output, "");
        assert_eq!(
            result.error.as_deref(),
            Some("Failed to ask question on channel 'wss': the client went away")
        );
    }
}
