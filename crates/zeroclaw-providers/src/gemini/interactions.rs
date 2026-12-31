//! Gemini Interactions API wire protocol (`/v1beta/interactions` and
//! `/v1beta/interactions:createPerUserQuota`).
//!
//! Supports:
//! - Multi-turn stateless step history (`input: [{type: "user_input" | "model_output" | "thought" | "function_call" | "function_result", ...}]`)
//! - Native function calling (`function_call` / `function_result`)
//! - Extended thinking (`thinking_level`, `thinking_summaries`, thought
//!   signatures round-tripped in `reasoning_content` and tool `extra_content`)
//! - Non-streaming and SSE streaming (`step.*` modern events and legacy
//!   `content.*` / `interaction.complete` aliases)
//! - Full token usage including cached input tokens and thought tokens

use crate::traits::{
    ChatMessage, ChatResponse as ProviderChatResponse, StreamChunk, StreamError, StreamEvent,
    TokenUsage, ToolCall as ProviderToolCall,
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use zeroclaw_api::tool::ToolSpec;

/// Parameters for building a Gemini Interactions API request.
pub(crate) struct InteractionsBuildParams<'a> {
    pub model: &'a str,
    pub messages: &'a [ChatMessage],
    pub tools: Option<&'a [ToolSpec]>,
    pub cleaned_tool_schemas: &'a [Value],
    pub temperature: Option<f64>,
    pub max_output_tokens: u32,
    pub thinking_level: Option<&'a str>,
    pub thinking_summaries: Option<&'a str>,
    pub replay_assistant_reasoning: bool,
    pub stream: bool,
    pub tool_instructions: Option<&'a str>,
    pub provider_extra: Option<&'a Value>,
}

/// Canonical durable encoding of Gemini signed thought blocks stored inside
/// `ChatResponse::reasoning_content` for lossless multi-turn replay.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ReplayThoughtBlock {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

/// Encode signed/text thought blocks into the newline-delimited JSON contract
/// used by `ChatResponse::reasoning_content`.
pub(crate) fn encode_replay_thoughts(blocks: &[ReplayThoughtBlock]) -> Option<String> {
    let serialized: Vec<String> = blocks
        .iter()
        .filter(|b| {
            b.text.as_deref().is_some_and(|t| !t.is_empty())
                || b.signature.as_deref().is_some_and(|s| !s.is_empty())
        })
        .filter_map(|b| serde_json::to_string(b).ok())
        .collect();
    if serialized.is_empty() {
        None
    } else {
        Some(serialized.join("\n"))
    }
}

/// Decode `reasoning_content` back into [`ReplayThoughtBlock`]s.
/// Plain text lines that are not JSON thought blocks are preserved as unsigned
/// thought text blocks.
pub(crate) fn decode_replay_thoughts(raw: &str) -> Vec<ReplayThoughtBlock> {
    let mut blocks = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(block) = serde_json::from_str::<ReplayThoughtBlock>(trimmed)
            && (block.text.is_some() || block.signature.is_some())
        {
            blocks.push(block);
            continue;
        }
        blocks.push(ReplayThoughtBlock {
            text: Some(trimmed.to_string()),
            signature: None,
        });
    }
    blocks
}

/// Extract a Gemini `thoughtSignature` from `ToolCall::extra_content` using the
/// workspace's canonical `extra_content.google.thought_signature` layout.
pub(crate) fn extract_tool_thought_signature(extra_content: Option<&Value>) -> Option<String> {
    extra_content
        .and_then(|v| v.get("google"))
        .and_then(|g| g.get("thought_signature"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

/// Wrap a Gemini `thoughtSignature` into `ToolCall::extra_content`.
pub(crate) fn wrap_tool_thought_signature(sig: Option<String>) -> Option<Value> {
    sig.map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| json!({ "google": { "thought_signature": s } }))
}

/// Build the Interactions API JSON request body.
pub(crate) fn build_interactions_request(params: &InteractionsBuildParams<'_>) -> Result<Value> {
    let mut system_parts: Vec<String> = Vec::new();
    let mut steps: Vec<Value> = Vec::new();
    // Map `tool_call_id -> tool_name` from prior assistant tool_calls turns so
    // `function_result` steps always carry the matching function name.
    let mut call_id_to_name: HashMap<String, String> = HashMap::new();

    for msg in params.messages {
        match msg.role.as_str() {
            "system" => {
                if !msg.content.trim().is_empty() {
                    system_parts.push(msg.content.clone());
                }
            }
            "user" => {
                let items = build_user_content_items(&msg.content);
                append_content_step(&mut steps, "user_input", items);
            }
            "assistant" => {
                append_assistant_steps(
                    &mut steps,
                    &msg.content,
                    params.replay_assistant_reasoning,
                    &mut call_id_to_name,
                );
            }
            "tool" => {
                append_tool_result_steps(&mut steps, &msg.content, &call_id_to_name);
            }
            _ => {}
        }
    }

    // Ensure history ends on a user/tool step (same anchoring guarantee as generateContent).
    match steps
        .last()
        .and_then(|s| s.get("type"))
        .and_then(Value::as_str)
    {
        Some("user_input" | "function_result") => {}
        Some("model_output" | "thought" | "function_call") => {
            let has_client_step = steps.iter().any(|s| {
                matches!(
                    s.get("type").and_then(Value::as_str),
                    Some("user_input" | "function_result")
                )
            });
            if has_client_step {
                append_content_step(
                    &mut steps,
                    "user_input",
                    vec![json!({ "type": "text", "text": "[continue]" })],
                );
            } else {
                anyhow::bail!(
                    "gemini: history ends on model turns but contains no user turn; \
                     refusing to drop the model context or fabricate a context-free request"
                );
            }
        }
        _ => {
            append_content_step(
                &mut steps,
                "user_input",
                vec![json!({ "type": "text", "text": "[continue]" })],
            );
        }
    }

    let mut body = Map::new();
    let bare_model = params.model.strip_prefix("models/").unwrap_or(params.model);
    body.insert("model".into(), json!(bare_model));
    body.insert("input".into(), Value::Array(steps));
    body.insert("store".into(), json!(false));
    if params.stream {
        body.insert("stream".into(), json!(true));
    }

    if let Some(instructions) = params.tool_instructions
        && !instructions.trim().is_empty()
    {
        system_parts.push(instructions.to_string());
    }

    if !system_parts.is_empty() {
        body.insert(
            "system_instruction".into(),
            json!(system_parts.join("\n\n")),
        );
    }

    if let Some(tools) = params.tools
        && !tools.is_empty()
    {
        let tool_defs: Vec<Value> = tools
            .iter()
            .zip(params.cleaned_tool_schemas.iter())
            .map(|(spec, schema)| {
                json!({
                    "type": "function",
                    "name": spec.name,
                    "description": spec.description,
                    "parameters": schema,
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tool_defs));
    }

    let mut gen_cfg = Map::new();
    if let Some(temp) = params.temperature {
        gen_cfg.insert("temperature".into(), json!(temp));
    }
    gen_cfg.insert("max_output_tokens".into(), json!(params.max_output_tokens));
    if let Some(level) = params.thinking_level {
        gen_cfg.insert("thinking_level".into(), json!(level));
    }
    if let Some(summaries) = params.thinking_summaries {
        gen_cfg.insert("thinking_summaries".into(), json!(summaries));
    }
    body.insert("generation_config".into(), Value::Object(gen_cfg));

    if let Some(extra) = params.provider_extra
        && let Some(extra_obj) = extra.as_object()
    {
        for (k, v) in extra_obj {
            body.insert(k.clone(), v.clone());
        }
    }

    Ok(Value::Object(body))
}

fn append_content_step(steps: &mut Vec<Value>, step_type: &str, mut items: Vec<Value>) {
    if items.is_empty() {
        return;
    }
    if let Some(last) = steps.last_mut()
        && last.get("type").and_then(Value::as_str) == Some(step_type)
        && let Some(content) = last.get_mut("content").and_then(Value::as_array_mut)
    {
        content.append(&mut items);
        return;
    }
    steps.push(json!({
        "type": step_type,
        "content": items,
    }));
}

fn build_user_content_items(content: &str) -> Vec<Value> {
    let (text, image_refs) = crate::multimodal::parse_user_message_image_refs(content);

    let mut items = Vec::new();
    let trimmed = text.trim();
    if !trimmed.is_empty() {
        items.push(json!({ "type": "text", "text": trimmed }));
    }

    for uri in &image_refs {
        if let Some(item) = data_uri_to_interactions_image(uri) {
            items.push(item);
        }
    }

    if items.is_empty() {
        items.push(json!({ "type": "text", "text": content }));
    }
    items
}

fn data_uri_to_interactions_image(uri: &str) -> Option<Value> {
    let rest = uri.strip_prefix("data:")?;
    let (mime, after_semi) = rest.split_once(';')?;
    let mime = mime.trim();
    let b64 = after_semi.strip_prefix("base64,")?;
    let mut obj = Map::new();
    obj.insert("type".into(), json!("image"));
    obj.insert("mime_type".into(), json!(mime));
    obj.insert("data".into(), json!(b64));
    Some(Value::Object(obj))
}

fn append_assistant_steps(
    steps: &mut Vec<Value>,
    content: &str,
    replay_assistant_reasoning: bool,
    call_id_to_name: &mut HashMap<String, String>,
) {
    if let Ok(value) = serde_json::from_str::<Value>(content)
        && let Some(tool_calls_val) = value.get("tool_calls")
        && let Ok(parsed_calls) =
            serde_json::from_value::<Vec<ProviderToolCall>>(tool_calls_val.clone())
    {
        if replay_assistant_reasoning
            && let Some(rc) = value.get("reasoning_content").and_then(Value::as_str)
        {
            for block in decode_replay_thoughts(rc) {
                let mut thought = Map::new();
                thought.insert("type".into(), json!("thought"));
                if let Some(sig) = block.signature {
                    thought.insert("signature".into(), json!(sig));
                }
                if let Some(text) = block.text {
                    thought.insert("summary".into(), json!([{ "type": "text", "text": text }]));
                }
                steps.push(Value::Object(thought));
            }
        }

        if let Some(text) = value
            .get("content")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        {
            append_content_step(
                steps,
                "model_output",
                vec![json!({ "type": "text", "text": text })],
            );
        }

        for tc in parsed_calls {
            call_id_to_name.insert(tc.id.clone(), tc.name.clone());
            let args: Value =
                serde_json::from_str(&tc.arguments).unwrap_or_else(|_| Value::Object(Map::new()));
            let mut call_obj = Map::new();
            call_obj.insert("type".into(), json!("function_call"));
            call_obj.insert("id".into(), json!(tc.id));
            call_obj.insert("name".into(), json!(tc.name));
            call_obj.insert("arguments".into(), args);
            if let Some(sig) = extract_tool_thought_signature(tc.extra_content.as_ref()) {
                call_obj.insert("thought_signature".into(), json!(sig));
            }
            steps.push(Value::Object(call_obj));
        }

        return;
    }

    append_content_step(
        steps,
        "model_output",
        vec![json!({ "type": "text", "text": content })],
    );
}

fn append_tool_result_steps(
    steps: &mut Vec<Value>,
    content: &str,
    call_id_to_name: &HashMap<String, String>,
) {
    if let Ok(value) = serde_json::from_str::<Value>(content)
        && let Some(obj) = value.as_object()
    {
        let call_id = obj
            .get("tool_call_id")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let name = obj
            .get("tool_name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| call_id_to_name.get(&call_id).cloned())
            .unwrap_or_else(|| "tool".to_string());
        let body_text = obj.get("content").and_then(Value::as_str).unwrap_or("");

        let mut result_items = Vec::new();
        if !body_text.is_empty() {
            result_items.push(json!({ "type": "text", "text": body_text }));
        }
        if let Some(attachments) =
            zeroclaw_api::tool_carrier::native_attachments(obj.get("attachments"))
        {
            for marker in attachments {
                if let Some(item) = data_uri_to_interactions_image(&marker.target) {
                    result_items.push(item);
                }
            }
        }
        if result_items.is_empty() {
            result_items.push(json!({ "type": "text", "text": "" }));
        }

        steps.push(json!({
            "type": "function_result",
            "call_id": call_id,
            "name": name,
            "result": result_items,
        }));
        return;
    }

    append_content_step(
        steps,
        "user_input",
        vec![json!({ "type": "text", "text": content })],
    );
}

/// Parse a non-streaming Interactions API JSON response into ZeroClaw's
/// [`ProviderChatResponse`].
pub(crate) fn parse_interactions_response(body: &Value) -> Result<ProviderChatResponse> {
    if let Some(err) = body.get("error") {
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Unknown Interactions API error");
        anyhow::bail!("Gemini Interactions API error: {message}");
    }
    if body.get("status").and_then(Value::as_str) == Some("failed") {
        anyhow::bail!("Gemini Interactions API interaction failed");
    }

    let items = body
        .get("steps")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .or_else(|| body.get("outputs").and_then(Value::as_array))
        .cloned()
        .unwrap_or_default();

    let mut text_parts: Vec<String> = Vec::new();
    let mut tool_calls: Vec<ProviderToolCall> = Vec::new();
    let mut thought_blocks: Vec<ReplayThoughtBlock> = Vec::new();
    let mut last_thought_signature: Option<String> = None;

    for item in &items {
        collect_interactions_output_item(
            item,
            &mut text_parts,
            &mut tool_calls,
            &mut thought_blocks,
            &mut last_thought_signature,
        );
    }

    let text = if text_parts.is_empty() {
        if tool_calls.is_empty() {
            // Fall back to `output_text` or first thought text if no non-thought text arrived.
            body.get("output_text")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .or_else(|| thought_blocks.iter().find_map(|b| b.text.clone()))
        } else {
            None
        }
    } else {
        Some(text_parts.join(""))
    };

    let usage = body
        .get("usage")
        .or_else(|| body.get("total_usage"))
        .and_then(parse_interactions_usage);
    let reasoning_content = encode_replay_thoughts(&thought_blocks);

    Ok(ProviderChatResponse {
        text,
        tool_calls,
        usage,
        reasoning_content,
        output_blocks: items
            .iter()
            .flat_map(crate::output::content_blocks)
            .collect(),
    })
}

fn collect_interactions_output_item(
    item: &Value,
    text_parts: &mut Vec<String>,
    tool_calls: &mut Vec<ProviderToolCall>,
    thought_blocks: &mut Vec<ReplayThoughtBlock>,
    last_thought_signature: &mut Option<String>,
) {
    let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "model_output" => {
            if let Some(content) = item.get("content").and_then(Value::as_array) {
                for child in content {
                    collect_interactions_output_item(
                        child,
                        text_parts,
                        tool_calls,
                        thought_blocks,
                        last_thought_signature,
                    );
                }
            } else if let Some(text) = item
                .get("content")
                .or_else(|| item.get("text"))
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
            {
                text_parts.push(text.to_string());
            }
        }
        "text" => {
            if let Some(t) = item.get("text").and_then(Value::as_str)
                && !t.is_empty()
            {
                text_parts.push(t.to_string());
            }
        }
        "thought" => {
            let sig = extract_thought_signature_from_item(item);
            if sig.is_some() {
                *last_thought_signature = sig.clone();
            }
            let text = extract_thought_summary_from_item(item);
            thought_blocks.push(ReplayThoughtBlock {
                text,
                signature: sig,
            });
        }
        "function_call" | "tool_call" => {
            let fc = item.get("function_call").unwrap_or(item);
            if let Some(name) = fc.get("name").and_then(Value::as_str) {
                let id = fc
                    .get("id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                let args_val = fc
                    .get("arguments")
                    .or_else(|| fc.get("args"))
                    .cloned()
                    .unwrap_or_else(|| Value::Object(Map::new()));
                let arguments = match args_val {
                    Value::String(s) => s,
                    other => serde_json::to_string(&other).unwrap_or_else(|_| "{}".into()),
                };
                let sig = item
                    .get("thought_signature")
                    .or_else(|| item.get("thoughtSignature"))
                    .or_else(|| item.get("signature"))
                    .or_else(|| fc.get("thought_signature"))
                    .or_else(|| fc.get("thoughtSignature"))
                    .or_else(|| fc.get("signature"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .or_else(|| last_thought_signature.clone());
                tool_calls.push(ProviderToolCall {
                    id,
                    name: name.to_string(),
                    arguments,
                    extra_content: wrap_tool_thought_signature(sig),
                });
            }
        }
        "user_input" | "function_result" | "system_input" => {}
        _ => {}
    }
}

fn extract_thought_signature_from_item(item: &Value) -> Option<String> {
    item.get("signature")
        .or_else(|| item.get("thought").and_then(|t| t.get("signature")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn extract_thought_summary_from_item(item: &Value) -> Option<String> {
    let summary = item
        .get("summary")
        .or_else(|| item.get("thought").and_then(|t| t.get("summary")));
    if let Some(arr) = summary.and_then(Value::as_array) {
        let joined: String = arr
            .iter()
            .filter_map(|entry| entry.get("text").and_then(Value::as_str))
            .collect();
        if !joined.is_empty() {
            return Some(joined);
        }
    }
    if let Some(s) = summary.and_then(Value::as_str)
        && !s.is_empty()
    {
        return Some(s.to_string());
    }
    item.get("thought")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

pub(crate) fn parse_interactions_usage(usage: &Value) -> Option<TokenUsage> {
    let input_tokens = usage
        .get("total_input_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(Value::as_u64);
    let base_output = usage
        .get("total_output_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(Value::as_u64);
    let thought_tokens = usage
        .get("total_thought_tokens")
        .or_else(|| usage.get("thought_tokens"))
        .and_then(Value::as_u64);
    let output_tokens = match (base_output, thought_tokens) {
        (Some(out), Some(thought)) => Some(out.saturating_add(thought)),
        (Some(out), None) => Some(out),
        (None, Some(thought)) => Some(thought),
        (None, None) => None,
    };
    let cached_input_tokens = usage
        .get("total_cached_tokens")
        .or_else(|| usage.get("cached_tokens"))
        .and_then(Value::as_u64);
    let provider_total_tokens = usage.get("total_tokens").and_then(Value::as_u64);

    if input_tokens.is_none()
        && output_tokens.is_none()
        && cached_input_tokens.is_none()
        && provider_total_tokens.is_none()
    {
        return None;
    }

    Some(TokenUsage {
        input_tokens,
        output_tokens,
        cached_input_tokens,
        cache_creation_input_tokens: None,
        // Already counted in `output_tokens` above.
        reasoning_tokens: thought_tokens,
        provider_total_tokens,
        ..Default::default()
    })
}

/// Stateful accumulator for Interactions API SSE streaming (`step.*` & legacy `content.*`).
#[derive(Debug, Default)]
pub(crate) struct InteractionsStreamState {
    active_thought_text: String,
    active_thought_signature: Option<String>,
    last_thought_signature: Option<String>,
    emitted_reasoning: bool,
    emitted_usage: bool,
    saw_terminal_signal: bool,
    emitted_tool_call_ids: std::collections::HashSet<String>,
}

impl InteractionsStreamState {
    /// Whether the stream emitted an explicit terminal completion event
    /// (`interaction.completed`, `interaction.complete`, or `[DONE]`).
    pub(crate) fn saw_terminal_signal(&self) -> bool {
        self.saw_terminal_signal
    }

    /// Process one parsed SSE JSON payload and return zero or more ZeroClaw
    /// [`StreamEvent`]s (or an explicit [`StreamError`]).
    pub(crate) fn handle_event(
        &mut self,
        event_hint: Option<&str>,
        data: &str,
        count_tokens: bool,
    ) -> std::result::Result<Vec<StreamEvent>, StreamError> {
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        if trimmed == "[DONE]" {
            self.saw_terminal_signal = true;
            return Ok(Vec::new());
        }
        let val: Value = serde_json::from_str(trimmed).map_err(StreamError::Json)?;
        let event_type = val
            .get("event_type")
            .and_then(Value::as_str)
            .or(event_hint)
            .unwrap_or("");

        if event_type == "error" || event_type == "interaction.failed" || val.get("error").is_some()
        {
            let msg = val
                .get("error")
                .or_else(|| val.get("interaction").and_then(|i| i.get("error")))
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("Gemini Interactions stream error");
            return Err(StreamError::ModelProvider(msg.to_string()));
        }

        let mut events = Vec::new();
        match event_type {
            "step.delta" | "content.delta" => {
                if let Some(delta) = val.get("delta") {
                    self.handle_delta(delta, count_tokens, &mut events);
                }
            }
            "step.stop" | "content.stop" => {
                self.flush_active_thought(&mut events);
            }
            "interaction.completed" | "interaction.complete" => {
                let parsed = match val.get("interaction") {
                    Some(interaction) => Some(
                        parse_interactions_response(interaction)
                            .map_err(|err| StreamError::ModelProvider(err.to_string()))?,
                    ),
                    None => None,
                };
                self.saw_terminal_signal = true;
                self.flush_active_thought(&mut events);
                if let Some(parsed) = parsed {
                    // Emit any tool calls that were only finalized in the terminal payload.
                    for tc in parsed.tool_calls {
                        if self.emitted_tool_call_ids.insert(tc.id.clone()) {
                            events.push(StreamEvent::ToolCall(tc));
                        }
                    }
                    if let Some(usage) = parsed.usage
                        && !self.emitted_usage
                    {
                        self.emitted_usage = true;
                        events.push(StreamEvent::Usage(usage));
                    }
                }
            }
            _ => {
                // Handle streams that omit `event_type` and put `delta` directly at top level.
                if let Some(delta) = val.get("delta") {
                    self.handle_delta(delta, count_tokens, &mut events);
                }
            }
        }

        Ok(events)
    }

    pub(crate) fn finish(&mut self) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        self.flush_active_thought(&mut events);
        events
    }

    fn handle_delta(&mut self, delta: &Value, count_tokens: bool, events: &mut Vec<StreamEvent>) {
        let kind = delta.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "text" => {
                self.flush_active_thought(events);
                if let Some(text) = delta.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    let mut chunk = StreamChunk::delta(text);
                    if count_tokens {
                        chunk = chunk.with_token_estimate();
                    }
                    events.push(StreamEvent::TextDelta(chunk));
                }
            }
            "thought_summary" => {
                let text = delta
                    .get("content")
                    .and_then(|c| c.get("text"))
                    .or_else(|| delta.get("text"))
                    .and_then(Value::as_str);
                if let Some(t) = text
                    && !t.is_empty()
                {
                    self.active_thought_text.push_str(t);
                    events.push(StreamEvent::ThinkingDelta(t.to_string()));
                }
            }
            "thought_signature" => {
                if let Some(sig) = delta
                    .get("signature")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if self.active_thought_signature.is_some() {
                        self.flush_active_thought(events);
                    }
                    self.active_thought_signature = Some(sig.to_string());
                    self.last_thought_signature = Some(sig.to_string());
                }
            }
            "thought" => {
                if let Some(sig) = extract_thought_signature_from_item(delta) {
                    if self.active_thought_signature.is_some() {
                        self.flush_active_thought(events);
                    }
                    self.active_thought_signature = Some(sig.clone());
                    self.last_thought_signature = Some(sig);
                }
                if let Some(t) = extract_thought_summary_from_item(delta) {
                    self.active_thought_text.push_str(&t);
                    events.push(StreamEvent::ThinkingDelta(t));
                }
            }
            "function_call" => {
                self.flush_active_thought(events);
                if let Some(name) = delta.get("name").and_then(Value::as_str) {
                    let id = delta
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                    let args_val = delta
                        .get("arguments")
                        .or_else(|| delta.get("args"))
                        .cloned()
                        .unwrap_or_else(|| Value::Object(Map::new()));
                    let arguments = match args_val {
                        Value::String(s) => s,
                        other => serde_json::to_string(&other).unwrap_or_else(|_| "{}".into()),
                    };
                    let sig = delta
                        .get("thought_signature")
                        .or_else(|| delta.get("thoughtSignature"))
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                        .or_else(|| self.last_thought_signature.clone());
                    if self.emitted_tool_call_ids.insert(id.clone()) {
                        events.push(StreamEvent::ToolCall(ProviderToolCall {
                            id,
                            name: name.to_string(),
                            arguments,
                            extra_content: wrap_tool_thought_signature(sig),
                        }));
                    }
                }
            }
            _ => {}
        }
    }

    fn flush_active_thought(&mut self, events: &mut Vec<StreamEvent>) {
        if self.active_thought_text.is_empty() && self.active_thought_signature.is_none() {
            return;
        }
        let block = ReplayThoughtBlock {
            text: (!self.active_thought_text.is_empty())
                .then(|| std::mem::take(&mut self.active_thought_text)),
            signature: self.active_thought_signature.take(),
        };
        if let Some(encoded) = encode_replay_thoughts(&[block]) {
            let payload = if self.emitted_reasoning {
                format!("\n{encoded}")
            } else {
                self.emitted_reasoning = true;
                encoded
            };
            events.push(StreamEvent::ReasoningFinalized(payload));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn builds_interactions_request_with_tools_and_thought_roundtrip() {
        let tool = ToolSpec {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: Arc::new(json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            })),
            output: None,
            param_domains: std::collections::BTreeMap::new(),
        };
        let cleaned = vec![(*tool.parameters).clone()];
        let assistant_tool_msg = json!({
            "content": null,
            "reasoning_content": "{\"text\":\"Checking file\",\"signature\":\"sig-abc\"}",
            "tool_calls": [{
                "id": "call_1",
                "name": "read_file",
                "arguments": "{\"path\":\"config.toml\"}",
                "extra_content": { "google": { "thought_signature": "sig-abc" } }
            }]
        })
        .to_string();
        let tool_result_msg = json!({
            "tool_call_id": "call_1",
            "content": "model = \"gemini-4-neon\"",
            "attachments": []
        })
        .to_string();

        let messages = vec![
            ChatMessage::system("Be concise."),
            ChatMessage::user("Read config.toml"),
            ChatMessage::assistant(assistant_tool_msg),
            ChatMessage::tool(tool_result_msg),
        ];

        let req = build_interactions_request(&InteractionsBuildParams {
            model: "models/gemini-4-neon",
            messages: &messages,
            tools: Some(&[tool]),
            cleaned_tool_schemas: &cleaned,
            temperature: Some(0.5),
            max_output_tokens: 4096,
            thinking_level: Some("high"),
            thinking_summaries: Some("auto"),
            replay_assistant_reasoning: true,
            stream: true,
            tool_instructions: None,
            provider_extra: None,
        })
        .unwrap();

        assert_eq!(req["model"], "gemini-4-neon");
        assert_eq!(req["store"], false);
        assert_eq!(req["stream"], true);
        assert_eq!(req["system_instruction"], "Be concise.");
        assert_eq!(req["generation_config"]["thinking_level"], "high");
        assert_eq!(req["generation_config"]["thinking_summaries"], "auto");
        assert_eq!(req["tools"][0]["type"], "function");
        assert_eq!(req["tools"][0]["name"], "read_file");

        let input_steps = req["input"].as_array().unwrap();
        assert_eq!(input_steps.len(), 4);
        assert_eq!(input_steps[0]["type"], "user_input");
        assert_eq!(input_steps[0]["content"][0]["type"], "text");
        assert_eq!(input_steps[0]["content"][0]["text"], "Read config.toml");

        assert_eq!(input_steps[1]["type"], "thought");
        assert_eq!(input_steps[1]["signature"], "sig-abc");

        assert_eq!(input_steps[2]["type"], "function_call");
        assert_eq!(input_steps[2]["id"], "call_1");
        assert_eq!(input_steps[2]["name"], "read_file");
        assert_eq!(input_steps[2]["thought_signature"], "sig-abc");

        assert_eq!(input_steps[3]["type"], "function_result");
        assert_eq!(input_steps[3]["call_id"], "call_1");
        assert_eq!(input_steps[3]["name"], "read_file");
        assert_eq!(
            input_steps[3]["result"][0]["text"],
            "model = \"gemini-4-neon\""
        );
    }

    #[test]
    fn parses_documented_steps_with_model_output_and_ignores_user_input_echo() {
        let body = json!({
            "id": "v1_int_42",
            "status": "completed",
            "steps": [
                {
                    "type": "user_input",
                    "content": [{ "type": "text", "text": "What is the capital of France?" }]
                },
                {
                    "type": "thought",
                    "signature": "sig-thought-1",
                    "summary": [{ "type": "text", "text": "Recalling European capitals." }]
                },
                {
                    "type": "model_output",
                    "content": [
                        { "type": "text", "text": "The capital of France is " },
                        { "type": "text", "text": "Paris." }
                    ]
                }
            ],
            "usage": {
                "total_input_tokens": 12,
                "total_output_tokens": 8,
                "total_thought_tokens": 4
            }
        });

        let parsed = parse_interactions_response(&body).unwrap();
        assert_eq!(
            parsed.text.as_deref(),
            Some("The capital of France is Paris.")
        );
        assert!(parsed.tool_calls.is_empty());
        assert!(
            parsed
                .reasoning_content
                .as_deref()
                .is_some_and(|rc| rc.contains("sig-thought-1") && rc.contains("Recalling"))
        );
        let usage = parsed.usage.expect("usage expected");
        assert_eq!(usage.input_tokens, Some(12));
        assert_eq!(usage.output_tokens, Some(12));
    }

    #[test]
    fn interaction_completed_propagates_nested_error_without_marking_terminal() {
        let mut state = InteractionsStreamState::default();

        let err = state
            .handle_event(
                Some("interaction.completed"),
                r#"{"event_type":"interaction.completed","interaction":{"id":"i1","error":{"message":"Quota exceeded"}}}"#,
                false,
            )
            .expect_err("nested interaction error must propagate");

        assert!(
            matches!(err, StreamError::ModelProvider(ref msg) if msg.contains("Quota exceeded")),
            "unexpected error: {err:?}"
        );
        assert!(
            !state.saw_terminal_signal(),
            "failed terminal parse must not mark stream complete"
        );
    }

    #[test]
    fn parses_interactions_stream_deltas_thoughts_tools_and_usage() {
        let mut state = InteractionsStreamState::default();

        let e1 = state
            .handle_event(
                Some("step.delta"),
                r#"{"event_type":"step.delta","delta":{"type":"thought_summary","content":{"text":"Analyzing..."}}}"#,
                false,
            )
            .unwrap();
        assert!(matches!(&e1[0], StreamEvent::ThinkingDelta(t) if t == "Analyzing..."));

        let e2 = state
            .handle_event(
                Some("step.delta"),
                r#"{"event_type":"step.delta","delta":{"type":"thought_signature","signature":"enc-sig-1"}}"#,
                false,
            )
            .unwrap();
        assert!(e2.is_empty());

        let e3 = state
            .handle_event(
                Some("step.delta"),
                r#"{"event_type":"step.delta","delta":{"type":"function_call","id":"c1","name":"shell","arguments":{"cmd":"ls"}}}"#,
                false,
            )
            .unwrap();
        assert!(matches!(&e3[0], StreamEvent::ReasoningFinalized(r) if r.contains("enc-sig-1")));
        match &e3[1] {
            StreamEvent::ToolCall(tc) => {
                assert_eq!(tc.id, "c1");
                assert_eq!(tc.name, "shell");
                assert_eq!(
                    extract_tool_thought_signature(tc.extra_content.as_ref()).as_deref(),
                    Some("enc-sig-1")
                );
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }

        let e4 = state
            .handle_event(
                Some("interaction.completed"),
                r#"{"event_type":"interaction.completed","interaction":{"id":"i1","outputs":[],"usage":{"total_input_tokens":100,"total_cached_tokens":40,"total_output_tokens":20,"total_thought_tokens":15}}}"#,
                false,
            )
            .unwrap();
        match &e4[0] {
            StreamEvent::Usage(u) => {
                assert_eq!(u.input_tokens, Some(100));
                assert_eq!(u.cached_input_tokens, Some(40));
                assert_eq!(u.output_tokens, Some(35));
                assert_eq!(u.reasoning_tokens, Some(15));
            }
            other => panic!("expected Usage, got {other:?}"),
        }
        assert!(state.saw_terminal_signal());
    }

    #[test]
    fn consecutive_signed_thought_deltas_preserve_both_signatures() {
        let mut state = InteractionsStreamState::default();

        let e1 = state
            .handle_event(
                Some("step.delta"),
                r#"{"event_type":"step.delta","delta":{"type":"thought","signature":"sig-1","summary":[{"type":"text","text":"First"}]}}"#,
                false,
            )
            .unwrap();
        assert!(matches!(&e1[0], StreamEvent::ThinkingDelta(t) if t == "First"));

        let e2 = state
            .handle_event(
                Some("step.delta"),
                r#"{"event_type":"step.delta","delta":{"type":"thought","signature":"sig-2","summary":[{"type":"text","text":"Second"}]}}"#,
                false,
            )
            .unwrap();
        assert!(matches!(&e2[0], StreamEvent::ReasoningFinalized(r) if r.contains("sig-1")));
        assert!(matches!(&e2[1], StreamEvent::ThinkingDelta(t) if t == "Second"));

        let flushed = state.finish();
        assert!(matches!(&flushed[0], StreamEvent::ReasoningFinalized(r) if r.contains("sig-2")));
    }

    #[test]
    fn builds_interactions_request_with_prompt_guided_tool_instructions() {
        let messages = vec![ChatMessage::user("List files")];
        let req = build_interactions_request(&InteractionsBuildParams {
            model: "gemini-4-neon",
            messages: &messages,
            tools: None,
            cleaned_tool_schemas: &[],
            temperature: None,
            max_output_tokens: 1024,
            thinking_level: None,
            thinking_summaries: None,
            replay_assistant_reasoning: true,
            stream: false,
            tool_instructions: Some("Use <tool_call> tags to invoke tools."),
            provider_extra: None,
        })
        .unwrap();

        assert!(req.get("tools").is_none());
        assert_eq!(
            req["system_instruction"],
            "Use <tool_call> tags to invoke tools."
        );
    }
}
