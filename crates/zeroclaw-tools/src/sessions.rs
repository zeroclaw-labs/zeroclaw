//! Session inspection, history access, and the deprecated legacy append tool.

use async_trait::async_trait;
use serde_json::json;
use std::collections::BTreeSet;
use std::fmt::Write;
use std::sync::{Arc, OnceLock};
#[cfg(feature = "session-messages")]
use zeroclaw_api::session_message::{
    MessageValidationError, SessionMessage, SessionMessageBinding,
};
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult};
use zeroclaw_config::policy::SecurityPolicy;
use zeroclaw_config::policy::ToolOperation;
use zeroclaw_infra::acp_session_store::{
    AcpSessionAccess, AcpSessionData, AcpSessionStore, AcpSessionSummary,
};
use zeroclaw_infra::session_backend::{
    SESSION_SEARCH_DEFAULT_LIMIT, SESSION_SEARCH_MAX_LIMIT, SESSION_SEARCH_MIN_LIMIT,
    SessionBackend, SessionMessageQuery,
};
use zeroclaw_infra::session_prompts::{SessionPromptSetOutcome, validate_prompt};

static SESSION_PROMPT_LIST_DESCRIPTION: OnceLock<String> = OnceLock::new();
static SESSION_PROMPT_SET_DESCRIPTION: OnceLock<String> = OnceLock::new();
static SESSION_PROMPT_DELETE_DESCRIPTION: OnceLock<String> = OnceLock::new();

fn session_prompt_tool_msg(key: &str) -> String {
    crate::i18n::get_required_tool_string(key)
}

fn session_prompt_tool_msg_with_args(key: &str, args: &[(&str, &str)]) -> String {
    crate::i18n::get_required_tool_string_with_args(key, args)
}

fn current_session_prompt_key() -> Result<String, ToolResult> {
    let allowed = zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED
        .try_with(|allowed| *allowed)
        .unwrap_or(false);
    if !allowed {
        return Err(ToolResult {
            success: false,
            output: ToolOutput::default(),
            error: Some(session_prompt_tool_msg(
                "tool-session-prompt-error-no-context",
            )),
        });
    }
    zeroclaw_api::TOOL_LOOP_SESSION_KEY
        .try_with(Clone::clone)
        .ok()
        .flatten()
        .ok_or_else(|| ToolResult {
            success: false,
            output: ToolOutput::default(),
            error: Some(session_prompt_tool_msg(
                "tool-session-prompt-error-no-context",
            )),
        })
}

fn current_session_backend() -> Result<Arc<dyn SessionBackend>, ToolResult> {
    zeroclaw_infra::session_backend::TOOL_LOOP_SESSION_PROMPT_TURN
        .try_with(|turn| turn.as_ref().map(|turn| turn.backend.clone()))
        .ok()
        .flatten()
        .ok_or_else(|| ToolResult {
            success: false,
            output: ToolOutput::default(),
            error: Some(session_prompt_tool_msg(
                "tool-session-prompt-error-no-backend",
            )),
        })
}

fn current_session_prompt_budget() -> Option<zeroclaw_infra::session_backend::SessionPromptBudget> {
    zeroclaw_infra::session_backend::TOOL_LOOP_SESSION_PROMPT_TURN
        .try_with(|turn| turn.as_ref().and_then(|turn| turn.budget))
        .ok()
        .flatten()
}

fn current_session_prompt_owner(
    key: &str,
) -> Result<zeroclaw_infra::session_backend::SessionPromptOwner, ToolResult> {
    zeroclaw_infra::session_backend::TOOL_LOOP_SESSION_PROMPT_TURN
        .try_with(|turn| turn.as_ref().and_then(|turn| turn.owner.clone()))
        .ok()
        .flatten()
        .filter(|owner| owner.belongs_to(key))
        .ok_or_else(|| ToolResult {
            success: false,
            output: ToolOutput::default(),
            error: Some(session_prompt_tool_msg(
                "tool-session-prompt-error-no-context",
            )),
        })
}

static SESSIONS_SEND_DESCRIPTION: OnceLock<String> = OnceLock::new();
#[cfg(feature = "session-messages")]
static SESSIONS_MESSAGE_DESCRIPTION: OnceLock<String> = OnceLock::new();

/// Agent-scoped access to the durable ACP session store.
///
/// The handle is attached by ACP server and RPC ACP Agent construction. Each tool
/// execution still verifies that the task-local session key names a live ACP
/// session owned by `agent_alias`; construction for an alias alone is not an
/// ACP invocation grant.
/// Listing exposes live sessions only. History may read a killed target's
/// retained transcript when it belongs to the same agent; this does not revive it.
#[derive(Clone)]
pub struct AcpSessionReadView {
    store: Arc<AcpSessionStore>,
    agent_alias: Arc<str>,
}

enum AcpTargetAccess {
    Inactive,
    Owned,
    Foreign,
    Missing,
}

impl AcpSessionReadView {
    pub fn new(store: Arc<AcpSessionStore>, agent_alias: impl Into<String>) -> Self {
        Self {
            store,
            agent_alias: Arc::from(agent_alias.into()),
        }
    }

    fn is_active(&self) -> anyhow::Result<bool> {
        let Some(current_key) = current_session_key() else {
            return Ok(false);
        };
        self.store
            .is_live_session_for_agent(&current_key, &self.agent_alias)
    }

    fn active_summaries(&self) -> anyhow::Result<Option<Vec<AcpSessionSummary>>> {
        let Some(current_key) = current_session_key() else {
            return Ok(None);
        };
        let summaries = self.store.list_live_sessions_by_agent(&self.agent_alias)?;
        if summaries
            .iter()
            .any(|summary| summary.session_uuid == current_key)
        {
            Ok(Some(summaries))
        } else {
            Ok(None)
        }
    }

    fn classify_target(&self, session_id: &str) -> anyhow::Result<AcpTargetAccess> {
        if !self.is_active()? {
            return Ok(AcpTargetAccess::Inactive);
        }
        Ok(
            match self
                .store
                .classify_session_for_agent(session_id, &self.agent_alias)?
            {
                AcpSessionAccess::Owned => AcpTargetAccess::Owned,
                AcpSessionAccess::Foreign => AcpTargetAccess::Foreign,
                AcpSessionAccess::Missing => AcpTargetAccess::Missing,
            },
        )
    }

    fn load_owned(&self, session_id: &str) -> anyhow::Result<Option<AcpSessionData>> {
        self.store
            .load_session_for_agent(session_id, &self.agent_alias)
    }

    fn all_session_ids(&self) -> anyhow::Result<std::collections::BTreeSet<String>> {
        Ok(self.store.list_session_ids()?.into_iter().collect())
    }
}

fn current_session_key() -> Option<String> {
    zeroclaw_api::TOOL_LOOP_SESSION_KEY
        .try_with(Clone::clone)
        .ok()
        .flatten()
}

fn tool_msg_with_args(key: &str, args: &[(&str, &str)]) -> String {
    crate::i18n::get_required_tool_string_with_args(key, args)
}

fn tool_msg(key: &str) -> String {
    crate::i18n::get_required_tool_string(key)
}

fn session_history_header(session_id: &str, shown: usize, total: usize) -> String {
    let shown = shown.to_string();
    let total = total.to_string();
    tool_msg_with_args(
        "tool-sessions-history-header",
        &[
            ("session_id", session_id),
            ("shown", &shown),
            ("total", &total),
        ],
    )
}

fn acp_send_unsupported() -> String {
    tool_msg_with_args(
        "tool-sessions-send-error-acp-unsupported",
        &[
            ("tool", "sessions_send"),
            ("channel", "ACP"),
            ("product", "Code"),
        ],
    )
}

/// Validate that a session ID is non-empty and contains at least one
/// alphanumeric character (prevents blank keys after sanitization).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionValidationError {
    Empty,
    NoAlphanumeric,
}

impl SessionValidationError {
    fn message(self) -> &'static str {
        match self {
            Self::Empty | Self::NoAlphanumeric => {
                "Invalid 'session_id': must be non-empty and contain at least one alphanumeric character."
            }
        }
    }

    fn into_tool_result(self) -> ToolResult {
        ToolResult {
            success: false,
            output: ToolOutput::default(),
            error: Some(self.message().into()),
        }
    }
}

fn validate_session_id(session_id: &str) -> Result<(), SessionValidationError> {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        return Err(SessionValidationError::Empty);
    }
    if !trimmed.chars().any(|c| c.is_alphanumeric()) {
        return Err(SessionValidationError::NoAlphanumeric);
    }
    Ok(())
}

/// Chat-mode RPC sessions run their turns under the bare session ID but store
/// their transcript and metadata under this prefix.
#[cfg(feature = "session-messages")]
const RPC_SESSION_KEY_PREFIX: &str = "rpc_";

fn resolve_existing_session_key(backend: &dyn SessionBackend, session_id: &str) -> Option<String> {
    let requested = session_id.trim();
    let sessions = backend.list_sessions();
    if sessions.iter().any(|key| key == requested) {
        return Some(requested.to_string());
    }
    if !requested.starts_with("gw_") {
        let gateway_key = format!("gw_{requested}");
        if sessions.iter().any(|key| key == &gateway_key) {
            return Some(gateway_key);
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionOwnershipScope {
    agent_alias: String,
    channel_ids: BTreeSet<String>,
}

impl SessionOwnershipScope {
    pub fn for_agent(agent_alias: impl Into<String>) -> Self {
        Self {
            agent_alias: agent_alias.into(),
            channel_ids: BTreeSet::new(),
        }
    }

    pub fn with_channels<I, S>(agent_alias: impl Into<String>, channel_ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            agent_alias: agent_alias.into(),
            channel_ids: channel_ids.into_iter().map(Into::into).collect(),
        }
    }

    fn authorize(&self, backend: &dyn SessionBackend, session_id: &str) -> Result<String, String> {
        let Some(session_key) = resolve_existing_session_key(backend, session_id) else {
            return Ok(session_id.trim().to_string());
        };

        let Some(metadata) = backend.get_session_metadata(&session_key) else {
            return Err(format!(
                "Session '{session_id}' exists but has no ownership metadata; refusing destructive session operation from agent '{}'.",
                self.agent_alias
            ));
        };

        if let Some(owner) = metadata.agent_alias.as_deref() {
            if owner == self.agent_alias {
                return Ok(session_key);
            }
            return Err(format!(
                "Session '{session_id}' is owned by agent '{owner}', not '{}'.",
                self.agent_alias
            ));
        }

        if let Some(channel_id) = metadata.channel_id.as_deref() {
            if self.channel_ids.contains(channel_id) {
                return Ok(session_key);
            }
            return Err(format!(
                "Session '{session_id}' belongs to channel '{channel_id}', which is not owned by agent '{}'.",
                self.agent_alias
            ));
        }

        Err(format!(
            "Session '{session_id}' has no agent or channel ownership metadata; refusing destructive session operation from agent '{}'.",
            self.agent_alias
        ))
    }
}

// ── SessionsListTool ────────────────────────────────────────────────

/// Lists active sessions with their channel, last activity time, and message count.
pub struct SessionsListTool {
    backend: Arc<dyn SessionBackend>,
    acp_sessions: Option<AcpSessionReadView>,
}

impl SessionsListTool {
    pub fn new(backend: Arc<dyn SessionBackend>) -> Self {
        Self {
            backend,
            acp_sessions: None,
        }
    }

    pub fn with_acp_sessions(
        backend: Arc<dyn SessionBackend>,
        acp_sessions: AcpSessionReadView,
    ) -> Self {
        Self {
            backend,
            acp_sessions: Some(acp_sessions),
        }
    }
}

#[async_trait]
impl Tool for SessionsListTool {
    fn requires_unrestricted_principal(&self) -> bool {
        // Lists sessions other than the caller's own with no ownership check.
        true
    }

    fn name(&self) -> &str {
        "sessions_list"
    }

    fn description(&self) -> &str {
        "List all active conversation sessions with their channel, last activity time, and message count."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "limit": {
                    "type": "integer",
                    "description": "Max sessions to return (default: 50)"
                }
            }
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        let limit = args
            .get("limit")
            .and_then(serde_json::Value::as_u64)
            .map_or(50, |v| v as usize);

        let mut metadata: Vec<SessionListEntry> = self
            .backend
            .list_sessions_with_metadata()
            .into_iter()
            .map(|meta| SessionListEntry {
                channel: meta.key.split("__").next().unwrap_or(&meta.key).to_string(),
                key: meta.key,
                last_activity: meta.last_activity,
                message_count: meta.message_count,
            })
            .collect();

        if let Some(view) = &self.acp_sessions
            && let Some(acp_sessions) = view.active_summaries()?
        {
            let acp_ids = view.all_session_ids()?;
            metadata.retain(|entry| !acp_ids.contains(&entry.key));
            metadata.extend(acp_sessions.into_iter().map(|summary| SessionListEntry {
                key: summary.session_uuid,
                channel: "acp".to_string(),
                last_activity: summary.last_activity,
                message_count: summary.message_count,
            }));
            metadata.sort_by_key(|entry| std::cmp::Reverse(entry.last_activity));
        }

        if metadata.is_empty() {
            return Ok(ToolResult {
                success: true,
                output: "No active sessions found.".into(),
                error: None,
            });
        }

        let capped: Vec<_> = metadata.into_iter().take(limit).collect();
        let mut output = format!("Found {} session(s):\n", capped.len());
        for meta in &capped {
            let _ = writeln!(
                output,
                "- {}: channel={}, messages={}, last_activity={}",
                meta.key, meta.channel, meta.message_count, meta.last_activity
            );
        }

        Ok(ToolResult {
            success: true,
            output: output.into(),
            error: None,
        })
    }
}

struct SessionListEntry {
    key: String,
    channel: String,
    last_activity: chrono::DateTime<chrono::Utc>,
    message_count: usize,
}

// ── SessionsSearchTool ─────────────────────────────────────────────

static SESSIONS_SEARCH_DESCRIPTION: OnceLock<String> = OnceLock::new();

/// Searches message content across the calling agent's own sessions.
pub struct SessionsSearchTool {
    backend: Arc<dyn SessionBackend>,
    agent_alias: String,
}

impl SessionsSearchTool {
    pub fn new(backend: Arc<dyn SessionBackend>, agent_alias: impl Into<String>) -> Self {
        Self {
            backend,
            agent_alias: agent_alias.into(),
        }
    }
}

#[async_trait]
impl Tool for SessionsSearchTool {
    fn requires_unrestricted_principal(&self) -> bool {
        // Searches the agent's other sessions without a principal ownership check.
        true
    }

    fn name(&self) -> &str {
        "sessions_search"
    }

    fn description(&self) -> &str {
        SESSIONS_SEARCH_DESCRIPTION.get_or_init(|| tool_msg("tool-sessions-search"))
    }

    fn parameters_schema(&self) -> serde_json::Value {
        let min = SESSION_SEARCH_MIN_LIMIT.to_string();
        let max = SESSION_SEARCH_MAX_LIMIT.to_string();
        let default = SESSION_SEARCH_DEFAULT_LIMIT.to_string();
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": tool_msg("tool-sessions-search-param-query")
                },
                "limit": {
                    "type": "integer",
                    "description": tool_msg_with_args(
                        "tool-sessions-search-param-limit",
                        &[("min", &min), ("max", &max), ("default", &default)],
                    )
                },
                "session_key": {
                    "type": "string",
                    "description": tool_msg("tool-sessions-search-param-session-key")
                },
                "roles": {
                    "type": "array",
                    "items": {
                        "type": "string",
                        "enum": ["user", "assistant", "tool"]
                    },
                    "description": tool_msg("tool-sessions-search-param-roles")
                }
            },
            "required": ["query"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        let query = args
            .get("query")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if query.trim().is_empty() {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(tool_msg("tool-sessions-search-error-empty-query")),
            });
        }

        let limit = match args.get("limit") {
            Some(value) => value
                .as_i64()
                .unwrap_or(SESSION_SEARCH_DEFAULT_LIMIT as i64)
                .clamp(
                    SESSION_SEARCH_MIN_LIMIT as i64,
                    SESSION_SEARCH_MAX_LIMIT as i64,
                ) as usize,
            None => SESSION_SEARCH_DEFAULT_LIMIT,
        };

        let session_key = args
            .get("session_key")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_string);

        let roles: Vec<String> = args
            .get("roles")
            .and_then(serde_json::Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|role| !role.is_empty())
                    .map(str::to_ascii_lowercase)
                    .collect()
            })
            .unwrap_or_default();

        let hits = match self.backend.search_messages(&SessionMessageQuery {
            query: query.to_string(),
            limit,
            session_key,
            roles,
            agent_alias: Some(self.agent_alias.clone()),
        }) {
            Ok(hits) => hits,
            Err(error) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(tool_msg_with_args(
                        "tool-sessions-search-error-search",
                        &[("err", &error.to_string())],
                    )),
                });
            }
        };

        Ok(ToolResult {
            success: true,
            output: serde_json::to_string(&hits)?.into(),
            error: None,
        })
    }
}

// ── SessionsHistoryTool ─────────────────────────────────────────────

/// Reads the message history of a specific session by ID.
pub struct SessionsHistoryTool {
    backend: Arc<dyn SessionBackend>,
    security: Arc<SecurityPolicy>,
    acp_sessions: Option<AcpSessionReadView>,
}

impl SessionsHistoryTool {
    pub fn new(backend: Arc<dyn SessionBackend>, security: Arc<SecurityPolicy>) -> Self {
        Self {
            backend,
            security,
            acp_sessions: None,
        }
    }

    pub fn with_acp_sessions(
        backend: Arc<dyn SessionBackend>,
        security: Arc<SecurityPolicy>,
        acp_sessions: AcpSessionReadView,
    ) -> Self {
        Self {
            backend,
            security,
            acp_sessions: Some(acp_sessions),
        }
    }
}

#[async_trait]
impl Tool for SessionsHistoryTool {
    fn requires_unrestricted_principal(&self) -> bool {
        // Reads sessions other than the caller's own with no ownership check.
        true
    }

    fn name(&self) -> &str {
        "sessions_history"
    }

    fn description(&self) -> &str {
        "Read the message history of a specific session by its session ID. Returns the last N messages."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "session_id": {
                    "type": "string",
                    "description": "The session ID to read history from (e.g. telegram__user123)"
                },
                "limit": {
                    "type": "integer",
                    "description": "Max messages to return, from most recent (default: 20)"
                }
            },
            "required": ["session_id"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        if let Err(error) = self
            .security
            .enforce_tool_operation(ToolOperation::Read, "sessions_history")
        {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(error),
            });
        }

        let session_id = args
            .get("session_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"param": "session_id"})),
                    "sessions: missing session_id parameter"
                );
                anyhow::Error::msg("Missing 'session_id' parameter")
            })?;

        if let Err(error) = validate_session_id(session_id) {
            return Ok(error.into_tool_result());
        }

        let limit = args
            .get("limit")
            .and_then(serde_json::Value::as_u64)
            .map_or(20, |v| v as usize);

        let mut require_existing_chat_session = false;
        if let Some(view) = &self.acp_sessions {
            match view.classify_target(session_id)? {
                AcpTargetAccess::Owned => {
                    let Some(session) = view.load_owned(session_id)? else {
                        return Ok(session_not_found(session_id));
                    };
                    return Ok(render_acp_history(&session, limit));
                }
                AcpTargetAccess::Foreign => return Ok(session_not_found(session_id)),
                AcpTargetAccess::Inactive => {}
                AcpTargetAccess::Missing => require_existing_chat_session = true,
            }
        }

        // Resolve the id the same way sessions_send does, so a dashboard
        // session id finds its `gw_<id>` transcript here too.
        let resolved_session_id =
            match resolve_existing_session_key(self.backend.as_ref(), session_id) {
                Some(session_key) => session_key,
                None if require_existing_chat_session => {
                    return Ok(session_not_found(session_id));
                }
                None => session_id.to_string(),
            };
        let messages = self.backend.load(&resolved_session_id);

        if messages.is_empty() {
            return Ok(ToolResult {
                success: true,
                output: format!("No messages found for session '{session_id}'.").into(),
                error: None,
            });
        }

        // Take the last `limit` messages
        let start = messages.len().saturating_sub(limit);
        let tail = &messages[start..];

        let mut output = format!(
            "{}\n",
            session_history_header(session_id, tail.len(), messages.len())
        );
        for msg in tail {
            let _ = writeln!(output, "[{}] {}", msg.role, msg.content);
        }

        Ok(ToolResult {
            success: true,
            output: output.into(),
            error: None,
        })
    }
}

fn render_acp_history(session: &AcpSessionData, limit: usize) -> ToolResult {
    let start = session.messages.len().saturating_sub(limit);
    let tail = &session.messages[start..];
    let mut output = format!(
        "{}\n",
        session_history_header(&session.session_uuid, tail.len(), session.messages.len())
    );
    for message in tail {
        match message {
            zeroclaw_api::model_provider::ConversationMessage::Chat(chat) => {
                let _ = writeln!(output, "[{}] {}", chat.role, chat.content);
            }
            zeroclaw_api::model_provider::ConversationMessage::AssistantToolCalls {
                text,
                tool_calls,
                ..
            } => {
                if let Some(text) = text.as_deref().filter(|text| !text.is_empty()) {
                    let _ = writeln!(output, "[assistant] {text}");
                }
                for call in tool_calls {
                    let _ = writeln!(output, "[assistant tool_call] {}", call.name);
                }
            }
            zeroclaw_api::model_provider::ConversationMessage::ToolResults(results) => {
                for result in results {
                    let _ = writeln!(output, "[tool {}] {}", result.tool_name, result.content);
                }
            }
        }
    }
    ToolResult {
        success: true,
        output: output.into(),
        error: None,
    }
}

fn session_not_found(session_id: &str) -> ToolResult {
    ToolResult {
        success: false,
        output: ToolOutput::default(),
        error: Some(format!(
            "Session '{session_id}' not found. Use sessions_list or sessions_current to choose an existing session. Gateway dashboard sessions are stored as 'gw_<session_id>'."
        )),
    }
}

// ── SessionsMessageTool ─────────────────────────────────────────────

/// The executing RPC turn supplies this capability.
#[cfg(feature = "session-messages")]
pub type SessionMessageEnqueue = Arc<dyn Fn(&SessionMessage) -> std::io::Result<()> + Send + Sync>;

/// The exact stored sender key and enqueue authority travel together.
#[cfg(feature = "session-messages")]
#[derive(Clone)]
pub struct SessionMessageSender {
    pub stored_key: String,
    pub enqueue: SessionMessageEnqueue,
}

#[cfg(feature = "session-messages")]
tokio::task_local! {
    pub static SESSION_MESSAGE_SENDER: Option<SessionMessageSender>;
}

#[cfg(feature = "session-messages")]
/// Async receiver-discretionary session messaging. Stores a durable message
/// event for the target session instead of appending to its history; the
/// receiving agent decides whether and how to respond.
pub struct SessionsMessageTool {
    backend: Arc<dyn SessionBackend>,
    security: Arc<SecurityPolicy>,
    /// Alias of the agent this tool instance runs for. When set, the source
    /// session's recorded alias must match it, so a session key alone cannot
    /// speak for another agent.
    agent_alias: Option<String>,
}

#[cfg(feature = "session-messages")]
impl SessionsMessageTool {
    pub fn new(
        backend: Arc<dyn SessionBackend>,
        security: Arc<SecurityPolicy>,
        agent_alias: Option<String>,
    ) -> Self {
        Self {
            backend,
            security,
            agent_alias,
        }
    }

    fn failure(error: String) -> ToolResult {
        ToolResult {
            success: false,
            output: ToolOutput::default(),
            error: Some(error),
        }
    }

    /// The verified source alias: the session's recorded alias, which must
    /// agree with the alias this tool is bound to when one is bound.
    fn source_alias<'a>(&'a self, recorded: Option<&'a str>) -> Result<&'a str, String> {
        match (self.agent_alias.as_deref(), recorded) {
            (Some(bound), Some(recorded)) if bound != recorded => Err(tool_msg_with_args(
                "tool-sessions-message-error-source-alias-mismatch",
                &[("bound", bound), ("recorded", recorded)],
            )),
            (_, Some(recorded)) => Ok(recorded),
            (_, None) => Err(tool_msg("tool-sessions-message-error-source-alias-missing")),
        }
    }

    fn verify_same_alias(source_alias: &str, target_alias: Option<&str>) -> Result<(), String> {
        match target_alias {
            Some(target) if target == source_alias => Ok(()),
            Some(target) => Err(tool_msg_with_args(
                "tool-sessions-message-error-cross-alias",
                &[("source", source_alias), ("target", target)],
            )),
            None => Err(tool_msg("tool-sessions-message-error-target-alias-missing")),
        }
    }
}

#[cfg(feature = "session-messages")]
#[async_trait]
impl Tool for SessionsMessageTool {
    fn requires_unrestricted_principal(&self) -> bool {
        // Same-alias routing is not a per-principal ownership check.
        true
    }

    fn name(&self) -> &str {
        "sessions_message"
    }

    fn description(&self) -> &str {
        SESSIONS_MESSAGE_DESCRIPTION
            .get_or_init(|| tool_msg("tool-sessions-message"))
            .as_str()
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "target_session_id": {
                    "type": "string",
                    "description": tool_msg("tool-sessions-message-param-target-session-id")
                },
                "message": {
                    "type": "string",
                    "description": tool_msg("tool-sessions-message-param-message")
                }
            },
            "required": ["target_session_id", "message"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        if let Err(error) = self
            .security
            .enforce_tool_operation(ToolOperation::Act, "sessions_message")
        {
            return Ok(Self::failure(error));
        }

        let Some(sender) = SESSION_MESSAGE_SENDER.try_with(Clone::clone).ok().flatten() else {
            return Ok(Self::failure(tool_msg(
                "tool-sessions-message-error-no-session-context",
            )));
        };
        let source_session_key = sender.stored_key;

        let Some(target_session_id) = args.get("target_session_id").and_then(|v| v.as_str()) else {
            return Ok(Self::failure(tool_msg_with_args(
                "tool-sessions-message-error-missing-param",
                &[("param", "target_session_id")],
            )));
        };

        let target_not_found = || {
            Self::failure(tool_msg_with_args(
                "tool-sessions-message-error-target-unsupported",
                &[("session_id", target_session_id)],
            ))
        };
        if !zeroclaw_api::session_keys::is_canonical_session_key(target_session_id) {
            return Ok(target_not_found());
        }

        let Some(message_body) = args.get("message").and_then(|v| v.as_str()) else {
            return Ok(Self::failure(tool_msg_with_args(
                "tool-sessions-message-error-missing-param",
                &[("param", "message")],
            )));
        };

        if message_body.trim().is_empty() {
            return Ok(Self::failure(tool_msg("tool-sessions-message-error-empty")));
        }

        if let Err(MessageValidationError::BodyTooLarge { actual, max }) =
            SessionMessage::validate_body_size(message_body)
        {
            let (actual, max) = (actual.to_string(), max.to_string());
            return Ok(Self::failure(tool_msg_with_args(
                "tool-sessions-message-error-too-large",
                &[("actual", &actual), ("max", &max)],
            )));
        }

        // RPC IDs may themselves start with "rpc_". Treating an ID as a
        // stored key first can silently deliver mail to a different session.
        let target_session_key = format!("{RPC_SESSION_KEY_PREFIX}{target_session_id}");
        let Some(target) = self.backend.get_session_metadata(&target_session_key) else {
            return Ok(target_not_found());
        };
        let source_metadata = self.backend.get_session_metadata(&source_session_key);
        let recorded_source = source_metadata
            .as_ref()
            .and_then(|m| m.agent_alias.as_deref());
        let target_alias = target.agent_alias.as_deref();

        let source_alias = match self.source_alias(recorded_source) {
            Ok(alias) => alias,
            Err(error) => return Ok(Self::failure(error)),
        };
        if let Err(error) = Self::verify_same_alias(source_alias, target_alias) {
            return Ok(Self::failure(error));
        }

        let Some(source) = source_metadata.as_ref() else {
            return Ok(Self::failure(tool_msg(
                "tool-sessions-message-error-unsupported",
            )));
        };
        let binding = SessionMessageBinding {
            source_owner: source.principal_id.clone(),
            target_owner: target.principal_id.clone(),
            source_created_at: source.created_at,
            target_created_at: target.created_at,
        };
        let delivery_id = uuid::Uuid::new_v4().to_string();
        let message = SessionMessage::new(
            delivery_id.clone(),
            source_session_key,
            target_session_key,
            message_body.to_string(),
            Some(source_alias.to_string()),
            target_alias.map(String::from),
        )
        .with_binding(binding);

        match (sender.enqueue)(&message) {
            Ok(()) => Ok(ToolResult {
                success: true,
                output: tool_msg_with_args(
                    "tool-sessions-message-output-sent",
                    &[
                        ("session_id", target_session_id),
                        ("delivery_id", &delivery_id),
                    ],
                )
                .into(),
                error: None,
            }),
            Err(e) if e.kind() == std::io::ErrorKind::Unsupported => Ok(Self::failure(tool_msg(
                "tool-sessions-message-error-unsupported",
            ))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(target_not_found()),
            Err(e) => {
                let error = e.to_string();
                Ok(Self::failure(tool_msg_with_args(
                    "tool-sessions-message-error-store",
                    &[("error", &error)],
                )))
            }
        }
    }
}

// ── SessionsSendTool ────────────────────────────────────────────────

/// Deprecated compatibility tool that appends content to Chat session history.
pub struct SessionsSendTool {
    backend: Arc<dyn SessionBackend>,
    security: Arc<SecurityPolicy>,
    acp_sessions: Option<AcpSessionReadView>,
}

impl SessionsSendTool {
    pub fn new(backend: Arc<dyn SessionBackend>, security: Arc<SecurityPolicy>) -> Self {
        Self {
            backend,
            security,
            acp_sessions: None,
        }
    }

    pub fn with_acp_sessions(
        backend: Arc<dyn SessionBackend>,
        security: Arc<SecurityPolicy>,
        acp_sessions: AcpSessionReadView,
    ) -> Self {
        Self {
            backend,
            security,
            acp_sessions: Some(acp_sessions),
        }
    }
}

#[async_trait]
impl Tool for SessionsSendTool {
    fn requires_unrestricted_principal(&self) -> bool {
        // Appends to sessions other than the caller's own with no ownership check.
        true
    }

    fn name(&self) -> &str {
        "sessions_send"
    }

    fn description(&self) -> &str {
        SESSIONS_SEND_DESCRIPTION
            .get_or_init(|| tool_msg("tool-sessions-send"))
            .as_str()
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "session_id": {
                    "type": "string",
                    "description": tool_msg("tool-sessions-send-param-session-id")
                },
                "message": {
                    "type": "string",
                    "description": tool_msg("tool-sessions-send-param-message")
                }
            },
            "required": ["session_id", "message"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        if let Err(error) = self
            .security
            .enforce_tool_operation(ToolOperation::Act, "sessions_send")
        {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(error),
            });
        }

        let session_id = args
            .get("session_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"param": "session_id"})),
                    "sessions: missing session_id parameter"
                );
                anyhow::Error::msg("Missing 'session_id' parameter")
            })?;

        if let Err(error) = validate_session_id(session_id) {
            return Ok(error.into_tool_result());
        }

        let message = args
            .get("message")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"param": "message"})),
                    "sessions: missing message parameter"
                );
                anyhow::Error::msg("Missing 'message' parameter")
            })?;

        if message.trim().is_empty() {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some("Message content must not be empty.".into()),
            });
        }

        if let Some(view) = &self.acp_sessions {
            match view.classify_target(session_id)? {
                AcpTargetAccess::Owned => {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(acp_send_unsupported()),
                    });
                }
                AcpTargetAccess::Foreign => return Ok(session_not_found(session_id)),
                AcpTargetAccess::Inactive | AcpTargetAccess::Missing => {}
            }
        }

        let requested = session_id.trim();
        let gateway_key = format!("gw_{requested}");
        let keys: &[&str] = if requested.starts_with("gw_") {
            &[requested]
        } else {
            &[requested, &gateway_key]
        };
        let target = match Arc::clone(&self.backend).admit_existing_append(
            keys,
            zeroclaw_infra::session_backend::AppendKeyLookup::Listed,
        ) {
            Ok(Some(target)) => target,
            Ok(None) => return Ok(session_not_found(session_id)),
            Err(error) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(tool_msg_with_args(
                        "tool-sessions-send-error-append",
                        &[("error", &error.to_string())],
                    )),
                });
            }
        };
        let target_session_key = target.key();

        let chat_msg = zeroclaw_api::model_provider::ChatMessage::user(message);

        match target.append(&chat_msg, &|_| Ok(Box::new(())), false, &mut || {}) {
            Ok(_) => {
                let output = if target_session_key == session_id.trim() {
                    tool_msg_with_args(
                        "tool-sessions-send-output-appended",
                        &[("session_id", target_session_key)],
                    )
                } else {
                    tool_msg_with_args(
                        "tool-sessions-send-output-appended-alias",
                        &[
                            ("session_id", target_session_key),
                            ("requested_id", session_id),
                        ],
                    )
                };
                Ok(ToolResult {
                    success: true,
                    output: output.into(),
                    error: None,
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(session_not_found(session_id)),
            Err(e) => Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(tool_msg_with_args(
                    "tool-sessions-send-error-append",
                    &[("error", &e.to_string())],
                )),
            }),
        }
    }
}

// ── SessionsCurrentTool ────────────────────────────────────────────

/// Returns the session key and metadata for the currently active session.
/// Reads the session key from the `TOOL_LOOP_SESSION_KEY` task-local,
/// which is scoped around gateway and channel agent turns.
pub struct SessionsCurrentTool {
    backend: Arc<dyn SessionBackend>,
    acp_sessions: Option<AcpSessionReadView>,
}

impl SessionsCurrentTool {
    pub fn new(backend: Arc<dyn SessionBackend>) -> Self {
        Self {
            backend,
            acp_sessions: None,
        }
    }

    pub fn with_acp_sessions(
        backend: Arc<dyn SessionBackend>,
        acp_sessions: AcpSessionReadView,
    ) -> Self {
        Self {
            backend,
            acp_sessions: Some(acp_sessions),
        }
    }
}

#[async_trait]
impl Tool for SessionsCurrentTool {
    fn name(&self) -> &str {
        "sessions_current"
    }

    fn description(&self) -> &str {
        "Return the session key and metadata for the session this agent is currently running in."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {}
        })
    }

    async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ToolResult> {
        let session_key = current_session_key();

        let Some(key) = session_key else {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(
                    "No active session context. This tool is only available during a gateway session.".into(),
                ),
            });
        };

        let mut output = format!("Current session: {key}\n");
        if let Some(view) = &self.acp_sessions
            && view.is_active()?
        {
            let channel =
                tool_msg_with_args("tool-sessions-current-channel", &[("channel", "acp")]);
            let _ = writeln!(output, "{channel}");
            return Ok(ToolResult {
                success: true,
                output: output.into(),
                error: None,
            });
        }
        if let Some(meta) = self.backend.get_session_metadata(&key) {
            if let Some(name) = meta.name.filter(|name| !name.is_empty()) {
                let _ = writeln!(output, "Name: {name}");
            }
            if meta.message_count > 0 {
                let _ = writeln!(output, "Messages: {}", meta.message_count);
            }
        }

        Ok(ToolResult {
            success: true,
            output: output.into(),
            error: None,
        })
    }
}

// ── Session prompt attachment tools ────────────────────────────────

/// Lists prompt attachments for the active chat session only.
pub struct SessionPromptListTool {
    security: Arc<SecurityPolicy>,
}

impl SessionPromptListTool {
    pub fn new(security: Arc<SecurityPolicy>) -> Self {
        Self { security }
    }
}

#[async_trait]
impl Tool for SessionPromptListTool {
    fn name(&self) -> &str {
        "session_prompt_list"
    }

    fn description(&self) -> &str {
        SESSION_PROMPT_LIST_DESCRIPTION
            .get_or_init(|| session_prompt_tool_msg("tool-session-prompt-list"))
            .as_str()
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({"type": "object", "properties": {}})
    }

    async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ToolResult> {
        if let Err(error) = self
            .security
            .enforce_tool_operation(ToolOperation::Read, self.name())
        {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(error),
            });
        }
        let key = match current_session_prompt_key() {
            Ok(key) => key,
            Err(result) => return Ok(result),
        };
        let backend = match current_session_backend() {
            Ok(backend) => backend,
            Err(result) => return Ok(result),
        };
        let owner = match current_session_prompt_owner(&key) {
            Ok(owner) => owner,
            Err(result) => return Ok(result),
        };
        match backend.list_session_prompts_for_owner(&owner) {
            Ok(prompts) => Ok(ToolResult {
                success: true,
                output: serde_json::to_string(
                    &prompts
                        .iter()
                        .map(|prompt| json!({"id": prompt.id, "content": prompt.content}))
                        .collect::<Vec<_>>(),
                )?
                .into(),
                error: None,
            }),
            Err(error) => Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(session_prompt_tool_msg_with_args(
                    "tool-session-prompt-error-list",
                    &[("err", &error.to_string())],
                )),
            }),
        }
    }
}

/// Creates or replaces one prompt attachment for the active chat session only.
pub struct SessionPromptSetTool {
    security: Arc<SecurityPolicy>,
}

impl SessionPromptSetTool {
    pub fn new(security: Arc<SecurityPolicy>) -> Self {
        Self { security }
    }
}

#[async_trait]
impl Tool for SessionPromptSetTool {
    fn name(&self) -> &str {
        "session_prompt_set"
    }
    fn description(&self) -> &str {
        SESSION_PROMPT_SET_DESCRIPTION
            .get_or_init(|| session_prompt_tool_msg("tool-session-prompt-set"))
            .as_str()
    }
    fn parameters_schema(&self) -> serde_json::Value {
        json!({"type": "object", "properties": {
            "id": {"type": "string", "description": session_prompt_tool_msg("tool-session-prompt-param-id")},
            "content": {"type": "string", "description": session_prompt_tool_msg("tool-session-prompt-param-content")}
        }, "required": ["id", "content"]})
    }
    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        if let Err(error) = self
            .security
            .enforce_tool_operation(ToolOperation::Act, self.name())
        {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(error),
            });
        }
        let Some(id) = args.get("id").and_then(serde_json::Value::as_str) else {
            anyhow::bail!(session_prompt_tool_msg(
                "tool-session-prompt-error-missing-id"
            ));
        };
        let Some(content) = args.get("content").and_then(serde_json::Value::as_str) else {
            anyhow::bail!(session_prompt_tool_msg(
                "tool-session-prompt-error-missing-content"
            ));
        };
        let key = match current_session_prompt_key() {
            Ok(key) => key,
            Err(result) => return Ok(result),
        };
        let backend = match current_session_backend() {
            Ok(backend) => backend,
            Err(result) => return Ok(result),
        };
        let (id, content) = match validate_prompt(id, content) {
            Ok(values) => values,
            Err(error) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(session_prompt_tool_msg_with_args(
                        "tool-session-prompt-error-set",
                        &[("err", &error.to_string())],
                    )),
                });
            }
        };
        let owner = match current_session_prompt_owner(&key) {
            Ok(owner) => owner,
            Err(result) => return Ok(result),
        };
        match backend.set_session_prompt_for_owner(
            &owner,
            &id,
            &content,
            current_session_prompt_budget(),
        ) {
            Ok(SessionPromptSetOutcome::Created) => Ok(ToolResult {
                success: true,
                output: session_prompt_tool_msg_with_args(
                    "tool-session-prompt-set-created",
                    &[("id", &id)],
                )
                .into(),
                error: None,
            }),
            Ok(SessionPromptSetOutcome::Updated) => Ok(ToolResult {
                success: true,
                output: session_prompt_tool_msg_with_args(
                    "tool-session-prompt-set-updated",
                    &[("id", &id)],
                )
                .into(),
                error: None,
            }),
            Err(error) => Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(session_prompt_tool_msg_with_args(
                    "tool-session-prompt-error-set",
                    &[("err", &error.to_string())],
                )),
            }),
        }
    }
}

/// Deletes one prompt attachment from the active chat session only.
pub struct SessionPromptDeleteTool {
    security: Arc<SecurityPolicy>,
}

impl SessionPromptDeleteTool {
    pub fn new(security: Arc<SecurityPolicy>) -> Self {
        Self { security }
    }
}

#[async_trait]
impl Tool for SessionPromptDeleteTool {
    fn name(&self) -> &str {
        "session_prompt_delete"
    }
    fn description(&self) -> &str {
        SESSION_PROMPT_DELETE_DESCRIPTION
            .get_or_init(|| session_prompt_tool_msg("tool-session-prompt-delete"))
            .as_str()
    }
    fn parameters_schema(&self) -> serde_json::Value {
        json!({"type": "object", "properties": {"id": {"type": "string", "description": session_prompt_tool_msg("tool-session-prompt-param-id")}}, "required": ["id"]})
    }
    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        if let Err(error) = self
            .security
            .enforce_tool_operation(ToolOperation::Act, self.name())
        {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(error),
            });
        }
        let Some(id) = args.get("id").and_then(serde_json::Value::as_str) else {
            anyhow::bail!(session_prompt_tool_msg(
                "tool-session-prompt-error-missing-id"
            ));
        };
        let key = match current_session_prompt_key() {
            Ok(key) => key,
            Err(result) => return Ok(result),
        };
        let backend = match current_session_backend() {
            Ok(backend) => backend,
            Err(result) => return Ok(result),
        };
        let owner = match current_session_prompt_owner(&key) {
            Ok(owner) => owner,
            Err(result) => return Ok(result),
        };
        match backend.delete_session_prompt_for_owner(&owner, id) {
            Ok(true) => Ok(ToolResult {
                success: true,
                output: session_prompt_tool_msg_with_args(
                    "tool-session-prompt-delete-success",
                    &[("id", id)],
                )
                .into(),
                error: None,
            }),
            Ok(false) => Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(session_prompt_tool_msg_with_args(
                    "tool-session-prompt-error-missing",
                    &[("id", id)],
                )),
            }),
            Err(error) => Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(session_prompt_tool_msg_with_args(
                    "tool-session-prompt-error-delete",
                    &[("err", &error.to_string())],
                )),
            }),
        }
    }
}

// ── SessionResetTool ────────────────────────────────────────────────

/// Resets a session by clearing its message history and session-prompt
/// attachments. The session key remains valid for new messages. Useful for
/// cleaning up stale conversations without deleting the session entry itself.
pub struct SessionResetTool {
    backend: Arc<dyn SessionBackend>,
    security: Arc<SecurityPolicy>,
    ownership_scope: Option<SessionOwnershipScope>,
}

impl SessionResetTool {
    pub fn new(backend: Arc<dyn SessionBackend>, security: Arc<SecurityPolicy>) -> Self {
        Self {
            backend,
            security,
            ownership_scope: None,
        }
    }

    pub fn for_agent(
        backend: Arc<dyn SessionBackend>,
        security: Arc<SecurityPolicy>,
        ownership_scope: SessionOwnershipScope,
    ) -> Self {
        Self {
            backend,
            security,
            ownership_scope: Some(ownership_scope),
        }
    }
}

#[async_trait]
impl Tool for SessionResetTool {
    fn requires_unrestricted_principal(&self) -> bool {
        // Resets a session by id with no ownership check.
        true
    }

    fn name(&self) -> &str {
        "sessions_reset"
    }

    fn description(&self) -> &str {
        "Reset a session by clearing all its messages. The session can still receive new messages after reset."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "session_id": {
                    "type": "string",
                    "description": "The session ID to reset (e.g. telegram__user123)"
                }
            },
            "required": ["session_id"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        if let Err(error) = self
            .security
            .enforce_tool_operation(ToolOperation::Act, "sessions_reset")
        {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(error),
            });
        }

        let session_id = args
            .get("session_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"param": "session_id"})),
                    "sessions: missing session_id parameter"
                );
                anyhow::Error::msg("Missing 'session_id' parameter")
            })?;

        if let Err(error) = validate_session_id(session_id) {
            return Ok(error.into_tool_result());
        }

        let target_session_key = match &self.ownership_scope {
            Some(scope) => match scope.authorize(self.backend.as_ref(), session_id) {
                Ok(key) => key,
                Err(error) => {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(error),
                    });
                }
            },
            None => resolve_existing_session_key(self.backend.as_ref(), session_id)
                .unwrap_or_else(|| session_id.trim().to_string()),
        };

        match self.backend.reset_session(&target_session_key) {
            Ok(0) => Ok(ToolResult {
                success: true,
                output: format!("Session '{target_session_key}' is already empty.").into(),
                error: None,
            }),
            Ok(count) => Ok(ToolResult {
                success: true,
                output: format!("Session '{target_session_key}' reset ({count} messages cleared).")
                    .into(),
                error: None,
            }),
            Err(e) => Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!("Failed to reset session: {e}")),
            }),
        }
    }
}

// ── SessionDeleteTool ──────────────────────────────────────────────

/// Permanently deletes a session and all its messages. The session key
/// becomes invalid and must be recreated for new conversations.
pub struct SessionDeleteTool {
    backend: Arc<dyn SessionBackend>,
    security: Arc<SecurityPolicy>,
    ownership_scope: Option<SessionOwnershipScope>,
}

impl SessionDeleteTool {
    pub fn new(backend: Arc<dyn SessionBackend>, security: Arc<SecurityPolicy>) -> Self {
        Self {
            backend,
            security,
            ownership_scope: None,
        }
    }

    pub fn for_agent(
        backend: Arc<dyn SessionBackend>,
        security: Arc<SecurityPolicy>,
        ownership_scope: SessionOwnershipScope,
    ) -> Self {
        Self {
            backend,
            security,
            ownership_scope: Some(ownership_scope),
        }
    }
}

#[async_trait]
impl Tool for SessionDeleteTool {
    fn requires_unrestricted_principal(&self) -> bool {
        // Deletes a session by id with no ownership check.
        true
    }

    fn name(&self) -> &str {
        "sessions_delete"
    }

    fn description(&self) -> &str {
        "Permanently delete a session and all its messages. This cannot be undone."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "session_id": {
                    "type": "string",
                    "description": "The session ID to delete (e.g. telegram__user123)"
                }
            },
            "required": ["session_id"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        if let Err(error) = self
            .security
            .enforce_tool_operation(ToolOperation::Act, "sessions_delete")
        {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(error),
            });
        }

        let session_id = args
            .get("session_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"param": "session_id"})),
                    "sessions: missing session_id parameter"
                );
                anyhow::Error::msg("Missing 'session_id' parameter")
            })?;

        if let Err(error) = validate_session_id(session_id) {
            return Ok(error.into_tool_result());
        }

        let target_session_key = match &self.ownership_scope {
            Some(scope) => match scope.authorize(self.backend.as_ref(), session_id) {
                Ok(key) => key,
                Err(error) => {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(error),
                    });
                }
            },
            None => resolve_existing_session_key(self.backend.as_ref(), session_id)
                .unwrap_or_else(|| session_id.trim().to_string()),
        };

        let existed = !self.backend.load(&target_session_key).is_empty();

        match self.backend.delete_session(&target_session_key) {
            Ok(true) => Ok(ToolResult {
                success: true,
                output: format!("Session '{target_session_key}' deleted.").into(),
                error: None,
            }),
            Ok(false) if !existed => Ok(ToolResult {
                success: true,
                output: format!(
                    "Session '{target_session_key}' not found (may have already been deleted)."
                )
                .into(),
                error: None,
            }),
            Ok(false) => Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!(
                    "Session '{target_session_key}' exists but could not be deleted \
                     — the storage backend may not support this operation."
                )),
            }),
            Err(e) => Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!("Failed to delete session: {e}")),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use tempfile::TempDir;
    use zeroclaw_api::model_provider::ChatMessage;
    #[cfg(feature = "session-messages")]
    use zeroclaw_api::session_message::{MAX_MESSAGE_BODY_BYTES, SessionMessage};
    use zeroclaw_infra::session_backend::SessionMetadata;
    use zeroclaw_infra::session_prompts::render_session_prompts;
    use zeroclaw_infra::session_sqlite::SqliteSessionBackend;
    use zeroclaw_infra::session_store::SessionStore;

    fn test_security() -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy::default())
    }

    fn test_backend() -> (TempDir, Arc<dyn SessionBackend>) {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        (tmp, Arc::new(store))
    }

    fn seeded_backend() -> (TempDir, Arc<dyn SessionBackend>) {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        store
            .append("telegram__alice", &ChatMessage::user("Hello from Alice"))
            .unwrap();
        store
            .append(
                "telegram__alice",
                &ChatMessage::assistant("Hi Alice, how can I help?"),
            )
            .unwrap();
        store
            .append("discord__bob", &ChatMessage::user("Hey from Bob"))
            .unwrap();
        (tmp, Arc::new(store))
    }

    fn sqlite_backend() -> (TempDir, Arc<dyn SessionBackend>) {
        let tmp = TempDir::new().unwrap();
        let store = SqliteSessionBackend::new(tmp.path()).unwrap();
        (tmp, Arc::new(store))
    }

    struct MetadataBackend {
        inner: Arc<dyn SessionBackend>,
        metadata: Mutex<HashMap<String, SessionMetadata>>,
    }

    impl MetadataBackend {
        fn new(inner: Arc<dyn SessionBackend>, metadata: Vec<SessionMetadata>) -> Self {
            Self {
                inner,
                metadata: Mutex::new(
                    metadata
                        .into_iter()
                        .map(|entry| (entry.key.clone(), entry))
                        .collect(),
                ),
            }
        }
    }

    impl SessionBackend for MetadataBackend {
        fn load(&self, key: &str) -> Vec<ChatMessage> {
            self.inner.load(key)
        }

        fn append(&self, key: &str, msg: &ChatMessage) -> std::io::Result<()> {
            self.inner.append(key, msg)
        }

        fn remove_last(&self, key: &str) -> std::io::Result<bool> {
            self.inner.remove_last(key)
        }

        fn list_sessions(&self) -> Vec<String> {
            let mut sessions: Vec<String> = self.metadata.lock().unwrap().keys().cloned().collect();
            sessions.extend(self.inner.list_sessions());
            sessions.sort();
            sessions.dedup();
            sessions
        }

        fn list_sessions_with_metadata(&self) -> Vec<SessionMetadata> {
            self.metadata.lock().unwrap().values().cloned().collect()
        }

        fn clear_messages(&self, session_key: &str) -> std::io::Result<usize> {
            self.inner.clear_messages(session_key)
        }

        fn delete_session(&self, session_key: &str) -> std::io::Result<bool> {
            let deleted = self.inner.delete_session(session_key)?;
            if deleted {
                self.metadata.lock().unwrap().remove(session_key);
            }
            Ok(deleted)
        }

        fn get_session_metadata(&self, session_key: &str) -> Option<SessionMetadata> {
            self.metadata
                .lock()
                .unwrap()
                .get(session_key)
                .cloned()
                .or_else(|| self.inner.get_session_metadata(session_key))
        }

        fn session_exists(&self, session_key: &str) -> bool {
            self.metadata.lock().unwrap().contains_key(session_key)
                || self.inner.session_exists(session_key)
        }
    }

    struct FailingSearchBackend {
        inner: Arc<dyn SessionBackend>,
    }

    impl SessionBackend for FailingSearchBackend {
        fn load(&self, key: &str) -> Vec<ChatMessage> {
            self.inner.load(key)
        }

        fn append(&self, key: &str, msg: &ChatMessage) -> std::io::Result<()> {
            self.inner.append(key, msg)
        }

        fn remove_last(&self, key: &str) -> std::io::Result<bool> {
            self.inner.remove_last(key)
        }

        fn list_sessions(&self) -> Vec<String> {
            self.inner.list_sessions()
        }

        fn list_sessions_with_metadata(&self) -> Vec<SessionMetadata> {
            self.inner.list_sessions_with_metadata()
        }

        fn clear_messages(&self, session_key: &str) -> std::io::Result<usize> {
            self.inner.clear_messages(session_key)
        }

        fn delete_session(&self, session_key: &str) -> std::io::Result<bool> {
            self.inner.delete_session(session_key)
        }

        fn get_session_metadata(&self, session_key: &str) -> Option<SessionMetadata> {
            self.inner.get_session_metadata(session_key)
        }

        fn session_exists(&self, session_key: &str) -> bool {
            self.inner.session_exists(session_key)
        }

        fn search_messages(
            &self,
            _query: &SessionMessageQuery,
        ) -> std::io::Result<Vec<zeroclaw_infra::session_backend::SessionMessageHit>> {
            Err(std::io::Error::other("index unavailable"))
        }
    }

    fn session_metadata(
        key: &str,
        agent_alias: Option<&str>,
        channel_id: Option<&str>,
        message_count: usize,
    ) -> SessionMetadata {
        SessionMetadata {
            key: key.to_string(),
            name: None,
            title: None,
            created_at: Utc::now(),
            last_activity: Utc::now(),
            message_count,
            agent_alias: agent_alias.map(str::to_string),
            channel_id: channel_id.map(str::to_string),
            room_id: None,
            sender_id: None,
            principal_id: None,
        }
    }

    fn seeded_metadata_backend(
        metadata: Vec<SessionMetadata>,
    ) -> (TempDir, Arc<dyn SessionBackend>) {
        let (tmp, inner) = seeded_backend();
        (tmp, Arc::new(MetadataBackend::new(inner, metadata)))
    }

    // ── Session ID validation tests ─────────────────────────────────

    #[test]
    fn validate_session_id_rejects_empty() {
        assert_eq!(validate_session_id(""), Err(SessionValidationError::Empty));
    }

    #[test]
    fn validate_session_id_rejects_whitespace_only() {
        assert_eq!(
            validate_session_id("   "),
            Err(SessionValidationError::Empty)
        );
    }

    #[test]
    fn validate_session_id_rejects_non_alphanumeric() {
        assert_eq!(
            validate_session_id("///"),
            Err(SessionValidationError::NoAlphanumeric)
        );
    }

    #[test]
    fn validate_session_id_accepts_valid_id() {
        assert_eq!(validate_session_id("test_session_id"), Ok(()));
    }

    #[test]
    fn validation_error_message_starts_with_invalid() {
        assert!(
            SessionValidationError::Empty
                .message()
                .starts_with("Invalid")
        );
        assert!(
            SessionValidationError::NoAlphanumeric
                .message()
                .starts_with("Invalid")
        );
    }

    // ── SessionsListTool tests ──────────────────────────────────────

    #[tokio::test]
    async fn list_empty_sessions() {
        let (_tmp, backend) = test_backend();
        let tool = SessionsListTool::new(backend);
        let result = tool.execute(json!({})).await.unwrap();
        assert!(result.success);
        assert!(result.output.contains("No active sessions"));
    }

    #[tokio::test]
    async fn list_sessions_shows_all() {
        let (_tmp, backend) = seeded_backend();
        let tool = SessionsListTool::new(backend);
        let result = tool.execute(json!({})).await.unwrap();
        assert!(result.success);
        assert!(result.output.contains("2 session(s)"));
        assert!(result.output.contains("telegram__alice"));
        assert!(result.output.contains("discord__bob"));
    }

    #[tokio::test]
    async fn list_sessions_respects_limit() {
        let (_tmp, backend) = seeded_backend();
        let tool = SessionsListTool::new(backend);
        let result = tool.execute(json!({"limit": 1})).await.unwrap();
        assert!(result.success);
        assert!(result.output.contains("1 session(s)"));
    }

    #[tokio::test]
    async fn list_sessions_extracts_channel() {
        let (_tmp, backend) = seeded_backend();
        let tool = SessionsListTool::new(backend);
        let result = tool.execute(json!({})).await.unwrap();
        assert!(result.output.contains("channel=telegram"));
        assert!(result.output.contains("channel=discord"));
    }

    #[test]
    fn list_tool_name_and_schema() {
        let (_tmp, backend) = test_backend();
        let tool = SessionsListTool::new(backend);
        assert_eq!(tool.name(), "sessions_list");
        assert!(tool.parameters_schema()["properties"]["limit"].is_object());
    }

    // ── SessionsSearchTool tests ────────────────────────────────────

    #[tokio::test]
    async fn search_rejects_empty_query() {
        let (_tmp, backend) = sqlite_backend();
        let tool = SessionsSearchTool::new(backend, "rowan");
        let expected =
            crate::i18n::get_required_tool_string("tool-sessions-search-error-empty-query");
        for args in [json!({}), json!({"query": ""}), json!({"query": "   "})] {
            let result = tool.execute(args).await.unwrap();
            assert!(!result.success);
            assert_eq!(result.error.as_deref(), Some(expected.as_str()));
        }
    }

    #[test]
    fn search_tool_name_and_schema() {
        let (_tmp, backend) = sqlite_backend();
        let tool = SessionsSearchTool::new(backend, "rowan");
        assert_eq!(tool.name(), "sessions_search");
        assert!(!tool.description().is_empty());
        assert!(tool.parameters_schema()["properties"]["query"].is_object());
        assert!(tool.requires_unrestricted_principal());
    }

    #[tokio::test]
    async fn search_reports_backend_errors_instead_of_empty_results() {
        let (_tmp, inner) = sqlite_backend();
        let backend: Arc<dyn SessionBackend> = Arc::new(FailingSearchBackend { inner });
        let tool = SessionsSearchTool::new(backend, "rowan");
        let result = tool.execute(json!({"query": "needle"})).await.unwrap();
        assert!(!result.success);
        let expected = crate::i18n::get_required_tool_string_with_args(
            "tool-sessions-search-error-search",
            &[("err", "index unavailable")],
        );
        assert_eq!(result.error.as_deref(), Some(expected.as_str()));
    }

    #[tokio::test]
    async fn search_defaults_to_ten_hits_newest_first() {
        let (_tmp, backend) = sqlite_backend();
        backend.set_session_agent_alias("s1", "rowan").unwrap();
        for index in 0..12 {
            backend
                .append("s1", &ChatMessage::user(format!("needle message {index}")))
                .unwrap();
        }
        let tool = SessionsSearchTool::new(backend, "rowan");
        let result = tool.execute(json!({"query": "needle"})).await.unwrap();
        assert!(result.success);
        let hits: Vec<serde_json::Value> = serde_json::from_str(result.output.as_str()).unwrap();
        assert_eq!(hits.len(), 10);
        let ids: Vec<i64> = hits
            .iter()
            .map(|hit| hit["message_id"].as_i64().expect("message id"))
            .collect();
        assert!(ids.windows(2).all(|pair| pair[0] > pair[1]));
    }

    #[tokio::test]
    async fn search_happy_path_scopes_to_the_calling_agent() {
        let (_tmp, backend) = sqlite_backend();
        backend.set_session_agent_alias("mine", "rowan").unwrap();
        backend.set_session_agent_alias("theirs", "clover").unwrap();
        backend
            .append("mine", &ChatMessage::user("the deployment needle is green"))
            .unwrap();
        backend
            .append("theirs", &ChatMessage::user("their private needle"))
            .unwrap();
        let tool = SessionsSearchTool::new(backend, "rowan");
        let result = tool
            .execute(json!({"query": "needle", "roles": ["user"]}))
            .await
            .unwrap();
        assert!(result.success);
        let hits: Vec<serde_json::Value> = serde_json::from_str(result.output.as_str()).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["session_key"], "mine");
        assert_eq!(hits[0]["role"], "user");
        assert!(hits[0]["message_id"].as_i64().is_some());
        assert!(hits[0]["created_at"].as_str().is_some());
        assert!(
            hits[0]["snippet"]
                .as_str()
                .expect("snippet")
                .contains("needle")
        );
    }

    // ── SessionsHistoryTool tests ───────────────────────────────────

    #[tokio::test]
    async fn history_empty_session() {
        let (_tmp, backend) = test_backend();
        let tool = SessionsHistoryTool::new(backend, test_security());
        let result = tool
            .execute(json!({"session_id": "nonexistent"}))
            .await
            .unwrap();
        assert!(result.success);
        assert!(result.output.contains("No messages found"));
    }

    #[tokio::test]
    async fn history_returns_messages() {
        let (_tmp, backend) = seeded_backend();
        let tool = SessionsHistoryTool::new(backend, test_security());
        let result = tool
            .execute(json!({"session_id": "telegram__alice"}))
            .await
            .unwrap();
        assert!(result.success);
        assert!(result.output.contains("showing 2/2 messages"));
        assert!(result.output.contains("[user] Hello from Alice"));
        assert!(result.output.contains("[assistant] Hi Alice"));
    }

    #[tokio::test]
    async fn history_respects_limit() {
        let (_tmp, backend) = seeded_backend();
        let tool = SessionsHistoryTool::new(backend, test_security());
        let result = tool
            .execute(json!({"session_id": "telegram__alice", "limit": 1}))
            .await
            .unwrap();
        assert!(result.success);
        assert!(result.output.contains("showing 1/2 messages"));
        // Should show only the last message
        assert!(result.output.contains("[assistant]"));
        assert!(!result.output.contains("[user] Hello from Alice"));
    }

    #[tokio::test]
    async fn history_missing_session_id() {
        let (_tmp, backend) = test_backend();
        let tool = SessionsHistoryTool::new(backend, test_security());
        let result = tool.execute(json!({})).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("session_id"));
    }

    #[tokio::test]
    async fn history_rejects_empty_session_id() {
        let (_tmp, backend) = test_backend();
        let tool = SessionsHistoryTool::new(backend, test_security());
        let result = tool.execute(json!({"session_id": "   "})).await.unwrap();
        assert!(!result.success);
        assert!(result.error.is_some());
    }

    #[tokio::test]
    async fn history_accepts_dashboard_session_id() {
        let (_tmp, backend) = test_backend();
        backend
            .append("gw_operator-1", &ChatMessage::user("dashboard hello"))
            .unwrap();
        let tool = SessionsHistoryTool::new(backend, test_security());

        let result = tool
            .execute(json!({"session_id": "operator-1"}))
            .await
            .unwrap();

        assert!(result.success);
        assert!(
            result.output.contains("dashboard hello"),
            "{}",
            result.output.as_str()
        );
    }

    #[test]
    fn history_tool_name_and_schema() {
        let (_tmp, backend) = test_backend();
        let tool = SessionsHistoryTool::new(backend, test_security());
        assert_eq!(tool.name(), "sessions_history");
        let schema = tool.parameters_schema();
        assert!(schema["properties"]["session_id"].is_object());
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("session_id"))
        );
    }

    // ── SessionsSendTool tests ──────────────────────────────────────

    #[tokio::test]
    async fn send_appends_message_to_existing_session() {
        let (_tmp, backend) = test_backend();
        backend
            .append("telegram__alice", &ChatMessage::user("Hello from Alice"))
            .unwrap();
        let tool = SessionsSendTool::new(backend.clone(), test_security());
        let result = tool
            .execute(json!({
                "session_id": "telegram__alice",
                "message": "Hello from another agent"
            }))
            .await
            .unwrap();
        assert!(result.success);
        assert!(result.output.contains("Legacy content appended"));
        assert!(result.output.contains("ordinary 'user' message"));
        assert!(result.output.contains("No notification, live delivery"));
        assert!(result.output.contains("send_message_to_peer"));

        // Verify message was appended
        let messages = backend.load("telegram__alice");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].role, "user");
        assert_eq!(messages[1].content, "Hello from another agent");
    }

    #[tokio::test]
    async fn send_to_existing_session() {
        let (_tmp, backend) = seeded_backend();
        let tool = SessionsSendTool::new(backend.clone(), test_security());
        let result = tool
            .execute(json!({
                "session_id": "telegram__alice",
                "message": "Inter-agent message"
            }))
            .await
            .unwrap();
        assert!(result.success);

        let messages = backend.load("telegram__alice");
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[2].content, "Inter-agent message");
    }

    #[tokio::test]
    async fn send_to_gateway_session_accepts_dashboard_session_id() {
        let (_tmp, backend) = test_backend();
        backend
            .append(
                "gw_operator-1",
                &ChatMessage::assistant("Existing dashboard message"),
            )
            .unwrap();
        let tool = SessionsSendTool::new(backend.clone(), test_security());

        let result = tool
            .execute(json!({
                "session_id": "operator-1",
                "message": "Wake up"
            }))
            .await
            .unwrap();

        assert!(result.success);
        assert!(result.output.contains("gw_operator-1"));

        let gateway_messages = backend.load("gw_operator-1");
        assert_eq!(gateway_messages.len(), 2);
        assert_eq!(gateway_messages[1].role, "user");
        assert_eq!(gateway_messages[1].content, "Wake up");
        assert!(backend.load("operator-1").is_empty());
    }

    #[tokio::test]
    async fn send_rejects_unknown_session() {
        let (_tmp, backend) = test_backend();
        let tool = SessionsSendTool::new(backend.clone(), test_security());

        let result = tool
            .execute(json!({
                "session_id": "operator-1",
                "message": "Wake up"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("not found")
        );
        assert!(backend.load("operator-1").is_empty());
        assert!(backend.load("gw_operator-1").is_empty());
    }

    #[tokio::test]
    async fn send_rejects_empty_message() {
        let (_tmp, backend) = test_backend();
        let tool = SessionsSendTool::new(backend, test_security());
        let result = tool
            .execute(json!({
                "session_id": "telegram__alice",
                "message": "   "
            }))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.error.unwrap().contains("empty"));
    }

    #[tokio::test]
    async fn send_rejects_empty_session_id() {
        let (_tmp, backend) = test_backend();
        let tool = SessionsSendTool::new(backend, test_security());
        let result = tool
            .execute(json!({
                "session_id": "",
                "message": "hello"
            }))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.error.is_some());
    }

    #[tokio::test]
    async fn send_rejects_non_alphanumeric_session_id() {
        let (_tmp, backend) = test_backend();
        let tool = SessionsSendTool::new(backend, test_security());
        let result = tool
            .execute(json!({
                "session_id": "///",
                "message": "hello"
            }))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.error.is_some());
    }

    #[tokio::test]
    async fn send_missing_session_id() {
        let (_tmp, backend) = test_backend();
        let tool = SessionsSendTool::new(backend, test_security());
        let result = tool.execute(json!({"message": "hi"})).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("session_id"));
    }

    #[tokio::test]
    async fn send_missing_message() {
        let (_tmp, backend) = test_backend();
        let tool = SessionsSendTool::new(backend, test_security());
        let result = tool.execute(json!({"session_id": "telegram__alice"})).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("message"));
    }

    #[test]
    fn send_tool_name_and_schema() {
        let (_tmp, backend) = test_backend();
        let tool = SessionsSendTool::new(backend, test_security());
        assert_eq!(tool.name(), "sessions_send");
        let description = tool.description();
        assert!(description.contains("Deprecated legacy compatibility tool"));
        assert!(description.contains("does not notify or run the session"));
        assert!(description.contains("send_message_to_peer"));
        let schema = tool.parameters_schema();
        assert!(
            schema["properties"]["message"]["description"]
                .as_str()
                .unwrap()
                .contains("does not notify or run the session")
        );
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("session_id"))
        );
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("message"))
        );
    }

    // ── SessionsCurrentTool tests ──────────────────────────────────

    #[tokio::test]
    async fn sessions_current_returns_key_when_scoped() {
        let (tmp, backend) = test_backend();
        let _ = tmp;
        backend
            .append("gw_test-123", &ChatMessage::user("hello"))
            .unwrap();

        let tool = SessionsCurrentTool::new(backend);
        let result = zeroclaw_api::TOOL_LOOP_SESSION_KEY
            .scope(Some("gw_test-123".into()), tool.execute(json!({})))
            .await
            .unwrap();

        assert!(result.success);
        assert!(result.output.contains("gw_test-123"));
        assert!(result.output.contains("Messages: 1"));
    }

    #[tokio::test]
    async fn sessions_current_fails_without_scope() {
        let (_tmp, backend) = test_backend();
        let tool = SessionsCurrentTool::new(backend);

        let result = tool.execute(json!({})).await.unwrap();
        assert!(!result.success);
        assert!(result.error.unwrap().contains("No active session context"));
    }

    async fn scope_prompt_test<T>(
        backend: &Arc<dyn SessionBackend>,
        key: &str,
        owner: Option<zeroclaw_infra::session_backend::SessionPromptOwner>,
        budget: Option<zeroclaw_infra::session_backend::SessionPromptBudget>,
        future: impl std::future::Future<Output = T>,
    ) -> T {
        use zeroclaw_infra::session_backend::SessionPromptTurn;
        SessionPromptTurn::scope(
            true,
            Some(SessionPromptTurn {
                backend: backend.clone(),
                owner,
                budget,
            }),
            zeroclaw_api::TOOL_LOOP_SESSION_KEY.scope(Some(key.to_owned()), future),
        )
        .await
    }

    #[tokio::test]
    async fn session_prompt_tools_are_scoped_to_the_current_session() {
        let tmp = TempDir::new().unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(
            zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(tmp.path()).unwrap(),
        );
        backend
            .append("first", &ChatMessage::user("hello"))
            .unwrap();
        backend
            .append("second", &ChatMessage::user("hello"))
            .unwrap();

        let set = SessionPromptSetTool::new(test_security());
        let result = scope_prompt_test(
            &backend,
            "first",
            Some(backend.admit_session_prompt_owner("first").unwrap()),
            None,
            set.execute(json!({"id": "task", "content": "keep first"})),
        )
        .await
        .unwrap();
        assert!(result.success);
        assert_eq!(backend.list_session_prompts("second").unwrap().len(), 0);

        let list = SessionPromptListTool::new(test_security());
        let result = scope_prompt_test(
            &backend,
            "first",
            Some(backend.admit_session_prompt_owner("first").unwrap()),
            None,
            list.execute(json!({})),
        )
        .await
        .unwrap();
        assert!(result.success);
        assert!(result.output.contains("keep first"));

        let delete = SessionPromptDeleteTool::new(test_security());
        let result = scope_prompt_test(
            &backend,
            "first",
            Some(backend.admit_session_prompt_owner("first").unwrap()),
            None,
            delete.execute(json!({"id": "task"})),
        )
        .await
        .unwrap();
        assert!(result.success);
        assert!(backend.list_session_prompts("first").unwrap().is_empty());
    }

    #[tokio::test]
    async fn session_prompt_set_cannot_recreate_an_owner_deleted_during_the_turn() {
        let tmp = TempDir::new().unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(
            zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(tmp.path()).unwrap(),
        );
        backend
            .append("channel-session", &ChatMessage::user("start task"))
            .unwrap();
        let set = SessionPromptSetTool::new(test_security());

        let result = scope_prompt_test(
            &backend,
            "channel-session",
            Some(
                backend
                    .admit_session_prompt_owner("channel-session")
                    .unwrap(),
            ),
            None,
            async {
                // Deletion wins after turn admission but before a
                // late model-selected mutation reaches storage.
                backend.delete_session("channel-session").unwrap();
                set.execute(json!({"id": "task", "content": "obsolete task"}))
                    .await
            },
        )
        .await
        .unwrap();

        assert!(
            !result.success,
            "a deleted owner must reject the stale write"
        );
        assert!(!backend.session_exists("channel-session"));
        assert!(
            backend
                .list_session_prompts("channel-session")
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn session_prompt_set_rejects_an_over_budget_collection_without_writing() {
        let tmp = TempDir::new().unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(
            zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(tmp.path()).unwrap(),
        );
        backend
            .set_session_prompt("first", "task", "keep current")
            .unwrap();
        let current = render_session_prompts(&backend.list_session_prompts("first").unwrap());
        let host_prompt_chars = 100;
        let budget = zeroclaw_infra::session_backend::SessionPromptBudget::new(
            host_prompt_chars,
            host_prompt_chars + current.chars().count() + 2,
        );

        let set = SessionPromptSetTool::new(test_security());
        let result = scope_prompt_test(
            &backend,
            "first",
            Some(backend.admit_session_prompt_owner("first").unwrap()),
            Some(budget),
            set.execute(json!({"id": "task", "content": "would make the collection too large"})),
        )
        .await
        .unwrap();

        assert!(!result.success);
        assert!(result.error.is_some(), "rejection must report a tool error");
        let prompts = backend.list_session_prompts("first").unwrap();
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].content, "keep current");
    }

    #[tokio::test]
    async fn session_prompt_tools_cannot_access_a_same_key_successor() {
        let tmp = TempDir::new().unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(
            zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(tmp.path()).unwrap(),
        );
        let owner = backend.admit_session_prompt_owner("chat").unwrap();
        backend
            .set_session_prompt_for_owner(&owner, "task", "original", None)
            .unwrap();
        backend.delete_session("chat").unwrap();
        let successor = backend.admit_session_prompt_owner("chat").unwrap();
        backend
            .set_session_prompt_for_owner(&successor, "task", "replacement", None)
            .unwrap();
        scope_prompt_test(&backend, "chat", Some(owner), None, async {
            assert!(
                !SessionPromptListTool::new(test_security())
                    .execute(json!({}))
                    .await
                    .unwrap()
                    .success
            );
            assert!(
                !SessionPromptSetTool::new(test_security())
                    .execute(json!({"id":"task","content":"stale"}))
                    .await
                    .unwrap()
                    .success
            );
            assert!(
                !SessionPromptDeleteTool::new(test_security())
                    .execute(json!({"id":"task"}))
                    .await
                    .unwrap()
                    .success
            );
        })
        .await;
        assert_eq!(
            backend.list_session_prompts("chat").unwrap()[0].content,
            "replacement"
        );
    }

    #[tokio::test]
    async fn session_prompt_tools_reject_auxiliary_calls_without_session_scope() {
        let tmp = TempDir::new().unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(
            zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(tmp.path()).unwrap(),
        );
        let tool = SessionPromptListTool::new(test_security());

        let result = tool.execute(json!({})).await.unwrap();
        assert!(!result.success);
        assert!(
            result
                .error
                .unwrap()
                .contains("No active chat-session context")
        );

        let result = scope_prompt_test(
            &backend,
            "parent-chat",
            None,
            None,
            zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED.scope(false, tool.execute(json!({}))),
        )
        .await
        .unwrap();
        assert!(!result.success);
        assert!(
            result
                .error
                .unwrap()
                .contains("No active chat-session context")
        );
    }

    #[tokio::test]
    async fn sessions_current_includes_name() {
        let tmp = TempDir::new().unwrap();
        let sqlite = zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(tmp.path()).unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(sqlite);
        backend
            .append("gw_named", &ChatMessage::user("hi"))
            .unwrap();
        backend.set_session_name("gw_named", "My Chat").unwrap();

        let tool = SessionsCurrentTool::new(backend);
        let result = zeroclaw_api::TOOL_LOOP_SESSION_KEY
            .scope(Some("gw_named".into()), tool.execute(json!({})))
            .await
            .unwrap();

        assert!(result.success);
        assert!(result.output.contains("My Chat"));
    }

    #[tokio::test]
    async fn sessions_current_unknown_key_still_succeeds() {
        let (_tmp, backend) = test_backend();
        let tool = SessionsCurrentTool::new(backend);

        let result = zeroclaw_api::TOOL_LOOP_SESSION_KEY
            .scope(Some("gw_unknown".into()), tool.execute(json!({})))
            .await
            .unwrap();

        assert!(result.success);
        assert!(result.output.contains("gw_unknown"));
        assert!(!result.output.contains("Messages:"));
    }

    // ── SessionResetTool tests ─────────────────────────────────────

    #[tokio::test]
    async fn reset_clears_messages() {
        let (_tmp, backend) = seeded_backend();
        let tool = SessionResetTool::new(backend.clone(), test_security());
        let result = tool
            .execute(json!({"session_id": "telegram__alice"}))
            .await
            .unwrap();
        assert!(result.success);
        assert!(result.output.contains("2 messages cleared"));

        // Verify messages are gone
        let messages = backend.load("telegram__alice");
        assert!(messages.is_empty());
    }

    #[tokio::test]
    async fn reset_empty_session_is_noop() {
        let (_tmp, backend) = test_backend();
        let tool = SessionResetTool::new(backend, test_security());
        let result = tool
            .execute(json!({"session_id": "nonexistent"}))
            .await
            .unwrap();
        assert!(result.success);
        assert!(result.output.contains("already empty"));
    }

    #[tokio::test]
    async fn reset_does_not_affect_other_sessions() {
        let (_tmp, backend) = seeded_backend();
        let tool = SessionResetTool::new(backend.clone(), test_security());
        tool.execute(json!({"session_id": "telegram__alice"}))
            .await
            .unwrap();

        // Bob's session should be untouched
        let bob_msgs = backend.load("discord__bob");
        assert_eq!(bob_msgs.len(), 1);
    }

    #[tokio::test]
    async fn reset_scoped_allows_own_agent_session() {
        let (_tmp, backend) = seeded_metadata_backend(vec![session_metadata(
            "telegram__alice",
            Some("rowan"),
            None,
            2,
        )]);
        let tool = SessionResetTool::for_agent(
            backend.clone(),
            test_security(),
            SessionOwnershipScope::for_agent("rowan"),
        );

        let result = tool
            .execute(json!({"session_id": "telegram__alice"}))
            .await
            .unwrap();

        assert!(result.success);
        assert!(result.output.contains("2 messages cleared"));
        assert!(backend.load("telegram__alice").is_empty());
    }

    #[tokio::test]
    async fn reset_scoped_denies_other_agent_session() {
        let (_tmp, backend) = seeded_metadata_backend(vec![session_metadata(
            "telegram__alice",
            Some("sable"),
            None,
            2,
        )]);
        let tool = SessionResetTool::for_agent(
            backend.clone(),
            test_security(),
            SessionOwnershipScope::for_agent("rowan"),
        );

        let result = tool
            .execute(json!({"session_id": "telegram__alice"}))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(result.error.unwrap().contains("owned by agent 'sable'"));
        assert_eq!(backend.load("telegram__alice").len(), 2);
    }

    #[tokio::test]
    async fn reset_scoped_allows_owned_channel_session() {
        let (_tmp, backend) = seeded_metadata_backend(vec![session_metadata(
            "telegram__alice",
            None,
            Some("telegram.default"),
            2,
        )]);
        let tool = SessionResetTool::for_agent(
            backend.clone(),
            test_security(),
            SessionOwnershipScope::with_channels("rowan", ["telegram.default"]),
        );

        let result = tool
            .execute(json!({"session_id": "telegram__alice"}))
            .await
            .unwrap();

        assert!(result.success);
        assert!(backend.load("telegram__alice").is_empty());
    }

    #[tokio::test]
    async fn reset_scoped_denies_unowned_channel_session() {
        let (_tmp, backend) = seeded_metadata_backend(vec![session_metadata(
            "telegram__alice",
            None,
            Some("telegram.default"),
            2,
        )]);
        let tool = SessionResetTool::for_agent(
            backend.clone(),
            test_security(),
            SessionOwnershipScope::with_channels("rowan", ["discord.default"]),
        );

        let result = tool
            .execute(json!({"session_id": "telegram__alice"}))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(result.error.unwrap().contains("not owned by agent 'rowan'"));
        assert_eq!(backend.load("telegram__alice").len(), 2);
    }

    #[tokio::test]
    async fn reset_scoped_denies_legacy_unattributed_session() {
        let (_tmp, backend) = seeded_backend();
        let tool = SessionResetTool::for_agent(
            backend.clone(),
            test_security(),
            SessionOwnershipScope::for_agent("rowan"),
        );

        let result = tool
            .execute(json!({"session_id": "telegram__alice"}))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(
            result
                .error
                .unwrap()
                .contains("no agent or channel ownership metadata")
        );
        assert_eq!(backend.load("telegram__alice").len(), 2);
    }

    #[tokio::test]
    async fn reset_rejects_empty_session_id() {
        let (_tmp, backend) = test_backend();
        let tool = SessionResetTool::new(backend, test_security());
        let result = tool.execute(json!({"session_id": ""})).await.unwrap();
        assert!(!result.success);
        assert!(result.error.is_some());
    }

    #[test]
    fn reset_tool_name_and_schema() {
        let (_tmp, backend) = test_backend();
        let tool = SessionResetTool::new(backend, test_security());
        assert_eq!(tool.name(), "sessions_reset");
        let schema = tool.parameters_schema();
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("session_id"))
        );
    }

    // ── SessionDeleteTool tests ────────────────────────────────────

    #[tokio::test]
    async fn delete_removes_session() {
        let (_tmp, backend) = seeded_backend();
        let tool = SessionDeleteTool::new(backend.clone(), test_security());
        let result = tool
            .execute(json!({"session_id": "telegram__alice"}))
            .await
            .unwrap();
        assert!(result.success);
        assert!(result.output.contains("deleted"));

        // Verify session is gone
        let messages = backend.load("telegram__alice");
        assert!(messages.is_empty());
    }

    #[tokio::test]
    async fn delete_nonexistent_session_succeeds() {
        let (_tmp, backend) = test_backend();
        let tool = SessionDeleteTool::new(backend, test_security());
        let result = tool
            .execute(json!({"session_id": "nonexistent"}))
            .await
            .unwrap();
        assert!(result.success);
        assert!(result.output.contains("not found"));
    }

    #[tokio::test]
    async fn delete_does_not_affect_other_sessions() {
        let (_tmp, backend) = seeded_backend();
        let tool = SessionDeleteTool::new(backend.clone(), test_security());
        tool.execute(json!({"session_id": "telegram__alice"}))
            .await
            .unwrap();

        // Bob's session should be untouched
        let bob_msgs = backend.load("discord__bob");
        assert_eq!(bob_msgs.len(), 1);
    }

    #[tokio::test]
    async fn delete_scoped_allows_own_agent_session() {
        let (_tmp, backend) = seeded_metadata_backend(vec![session_metadata(
            "telegram__alice",
            Some("rowan"),
            None,
            2,
        )]);
        let tool = SessionDeleteTool::for_agent(
            backend.clone(),
            test_security(),
            SessionOwnershipScope::for_agent("rowan"),
        );

        let result = tool
            .execute(json!({"session_id": "telegram__alice"}))
            .await
            .unwrap();

        assert!(result.success);
        assert!(result.output.contains("deleted"));
        assert!(backend.load("telegram__alice").is_empty());
    }

    #[tokio::test]
    async fn delete_scoped_denies_other_agent_session() {
        let (_tmp, backend) = seeded_metadata_backend(vec![session_metadata(
            "telegram__alice",
            Some("sable"),
            None,
            2,
        )]);
        let tool = SessionDeleteTool::for_agent(
            backend.clone(),
            test_security(),
            SessionOwnershipScope::for_agent("rowan"),
        );

        let result = tool
            .execute(json!({"session_id": "telegram__alice"}))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(result.error.unwrap().contains("owned by agent 'sable'"));
        assert_eq!(backend.load("telegram__alice").len(), 2);
    }

    #[tokio::test]
    async fn delete_scoped_allows_owned_channel_session() {
        let (_tmp, backend) = seeded_metadata_backend(vec![session_metadata(
            "telegram__alice",
            None,
            Some("telegram.default"),
            2,
        )]);
        let tool = SessionDeleteTool::for_agent(
            backend.clone(),
            test_security(),
            SessionOwnershipScope::with_channels("rowan", ["telegram.default"]),
        );

        let result = tool
            .execute(json!({"session_id": "telegram__alice"}))
            .await
            .unwrap();

        assert!(result.success);
        assert!(backend.load("telegram__alice").is_empty());
    }

    #[tokio::test]
    async fn delete_scoped_denies_unowned_channel_session() {
        let (_tmp, backend) = seeded_metadata_backend(vec![session_metadata(
            "telegram__alice",
            None,
            Some("telegram.default"),
            2,
        )]);
        let tool = SessionDeleteTool::for_agent(
            backend.clone(),
            test_security(),
            SessionOwnershipScope::with_channels("rowan", ["discord.default"]),
        );

        let result = tool
            .execute(json!({"session_id": "telegram__alice"}))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(result.error.unwrap().contains("not owned by agent 'rowan'"));
        assert_eq!(backend.load("telegram__alice").len(), 2);
    }

    #[tokio::test]
    async fn delete_scoped_denies_legacy_unattributed_session() {
        let (_tmp, backend) = seeded_backend();
        let tool = SessionDeleteTool::for_agent(
            backend.clone(),
            test_security(),
            SessionOwnershipScope::for_agent("rowan"),
        );

        let result = tool
            .execute(json!({"session_id": "telegram__alice"}))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(
            result
                .error
                .unwrap()
                .contains("no agent or channel ownership metadata")
        );
        assert_eq!(backend.load("telegram__alice").len(), 2);
    }

    #[tokio::test]
    async fn delete_rejects_empty_session_id() {
        let (_tmp, backend) = test_backend();
        let tool = SessionDeleteTool::new(backend, test_security());
        let result = tool.execute(json!({"session_id": "   "})).await.unwrap();
        assert!(!result.success);
        assert!(result.error.is_some());
    }

    #[test]
    fn delete_tool_name_and_schema() {
        let (_tmp, backend) = test_backend();
        let tool = SessionDeleteTool::new(backend, test_security());
        assert_eq!(tool.name(), "sessions_delete");
        let schema = tool.parameters_schema();
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("session_id"))
        );
    }

    // ── NoOpDeleteBackend (test helper) ────────────────────────────

    /// Delegates everything except delete_session, which uses the trait
    /// default (returns Ok(false) without deleting anything).
    /// Coupled to SessionBackend's default — if that default changes,
    /// this wrapper's behavior changes too.
    struct NoOpDeleteBackend(Arc<dyn SessionBackend>);

    impl SessionBackend for NoOpDeleteBackend {
        fn load(&self, key: &str) -> Vec<ChatMessage> {
            self.0.load(key)
        }
        fn append(&self, key: &str, msg: &ChatMessage) -> std::io::Result<()> {
            self.0.append(key, msg)
        }
        fn remove_last(&self, key: &str) -> std::io::Result<bool> {
            self.0.remove_last(key)
        }
        fn list_sessions(&self) -> Vec<String> {
            self.0.list_sessions()
        }
    }

    #[tokio::test]
    async fn delete_detects_noop_backend() {
        let (_tmp, inner) = seeded_backend();
        let backend: Arc<dyn SessionBackend> = Arc::new(NoOpDeleteBackend(inner));
        let tool = SessionDeleteTool::new(backend, test_security());
        let result = tool
            .execute(json!({"session_id": "telegram__alice"}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.error.unwrap().contains("could not be deleted"));
    }

    fn acp_fixture() -> (
        TempDir,
        Arc<AcpSessionStore>,
        AcpSessionReadView,
        String,
        String,
        String,
    ) {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(AcpSessionStore::new(tmp.path()).unwrap());
        let current = "11111111-1111-4111-8111-111111111111".to_string();
        let other = "22222222-2222-4222-8222-222222222222".to_string();
        let foreign = "foreign-acp-session".to_string();
        store
            .create_session(&current, "rowan", "/current", None)
            .unwrap();
        store
            .append_turn(
                &current,
                &[zeroclaw_api::model_provider::ConversationMessage::Chat(
                    ChatMessage::user("current prompt"),
                )],
            )
            .unwrap();
        store
            .create_session(&other, "rowan", "/other", None)
            .unwrap();
        store
            .append_turn(
                &other,
                &[zeroclaw_api::model_provider::ConversationMessage::Chat(
                    ChatMessage::assistant("other answer"),
                )],
            )
            .unwrap();
        store
            .create_session(&foreign, "sable", "/foreign", None)
            .unwrap();
        let view = AcpSessionReadView::new(store.clone(), "rowan");
        (tmp, store, view, current, other, foreign)
    }

    #[test]
    fn acp_session_output_fluent_keys_interpolate_protocol_values() {
        let header = session_history_header("session-alpha", 37, 89);
        assert!(header.contains("session-alpha"));
        assert!(header.contains("37"));
        assert!(header.contains("89"));
        assert!(!header.contains("{tool-sessions-history-header}"));

        let channel = tool_msg_with_args("tool-sessions-current-channel", &[("channel", "acp")]);
        assert!(channel.contains("acp"));
        assert!(!channel.contains("{tool-sessions-current-channel}"));

        let unsupported = acp_send_unsupported();
        assert!(unsupported.contains("sessions_send"));
        assert!(unsupported.contains("ACP"));
        assert!(unsupported.contains("Code"));
        assert!(!unsupported.contains("{tool-sessions-send-error-acp-unsupported}"));
    }

    #[tokio::test]
    async fn acp_current_list_and_history_share_owned_session_view() {
        let (_acp_tmp, _store, view, current, other, _foreign) = acp_fixture();
        let (_chat_tmp, backend) = test_backend();
        let current_tool = SessionsCurrentTool::with_acp_sessions(backend.clone(), view.clone());
        let list_tool = SessionsListTool::with_acp_sessions(backend.clone(), view.clone());
        let history_tool = SessionsHistoryTool::with_acp_sessions(backend, test_security(), view);

        zeroclaw_api::TOOL_LOOP_SESSION_KEY
            .scope(Some(current.clone()), async {
                let current_result = current_tool.execute(json!({})).await.unwrap();
                assert!(current_result.success);
                assert!(current_result.output.contains(&current));
                let channel =
                    tool_msg_with_args("tool-sessions-current-channel", &[("channel", "acp")]);
                assert!(current_result.output.contains(&channel));

                let list_result = list_tool.execute(json!({})).await.unwrap();
                assert!(list_result.success);
                assert!(list_result.output.contains(&current));
                assert!(list_result.output.contains(&other));

                let current_history = history_tool
                    .execute(json!({"session_id": current}))
                    .await
                    .unwrap();
                assert!(current_history.success);
                assert!(
                    current_history
                        .output
                        .starts_with(&session_history_header(&current, 1, 1))
                );
                assert!(current_history.output.contains("current prompt"));

                let other_history = history_tool
                    .execute(json!({"session_id": other}))
                    .await
                    .unwrap();
                assert!(other_history.success);
                assert!(
                    other_history
                        .output
                        .starts_with(&session_history_header(&other, 1, 1))
                );
                assert!(other_history.output.contains("other answer"));
            })
            .await;
    }

    #[tokio::test]
    async fn killed_acp_targets_are_hidden_from_list_but_owned_history_remains_readable() {
        let (_acp_tmp, store, view, current, other, foreign) = acp_fixture();
        store
            .append_turn(
                &foreign,
                &[zeroclaw_api::model_provider::ConversationMessage::Chat(
                    ChatMessage::assistant("foreign retained answer"),
                )],
            )
            .unwrap();
        assert!(store.mark_session_killed(&other).unwrap());
        assert!(store.mark_session_killed(&foreign).unwrap());
        let (_chat_tmp, backend) = test_backend();
        let list = SessionsListTool::with_acp_sessions(backend.clone(), view.clone());
        let history = SessionsHistoryTool::with_acp_sessions(backend, test_security(), view);

        zeroclaw_api::TOOL_LOOP_SESSION_KEY
            .scope(Some(current.clone()), async {
                let listed = list.execute(json!({})).await.unwrap();
                assert!(listed.success);
                assert!(listed.output.contains(&current));
                assert!(!listed.output.contains(&other));
                assert!(!listed.output.contains(&foreign));

                let owned = history.execute(json!({"session_id": other})).await.unwrap();
                assert!(owned.success);
                assert!(owned.output.contains("other answer"));

                let denied = history
                    .execute(json!({"session_id": foreign}))
                    .await
                    .unwrap();
                let missing = history
                    .execute(json!({"session_id": "missing-acp-session"}))
                    .await
                    .unwrap();
                assert!(!denied.success);
                assert!(!missing.success);
                assert!(!denied.output.contains("foreign retained answer"));
                assert_eq!(
                    denied.error.unwrap().replace(&foreign, "<id>"),
                    missing
                        .error
                        .unwrap()
                        .replace("missing-acp-session", "<id>")
                );
            })
            .await;

        assert!(store.is_session_killed(&other).unwrap());
        assert!(store.is_session_killed(&foreign).unwrap());
    }

    #[tokio::test]
    async fn acp_list_unions_before_sorting_and_limit() {
        let (_acp_tmp, _store, view, current, _other, _foreign) = acp_fixture();
        let (_chat_tmp, inner) = test_backend();
        let old_chat = SessionMetadata {
            key: "telegram__old".into(),
            name: None,
            title: None,
            created_at: Utc::now() - chrono::Duration::days(2),
            last_activity: Utc::now() - chrono::Duration::days(1),
            message_count: 1,
            agent_alias: Some("rowan".into()),
            channel_id: Some("telegram.default".into()),
            room_id: None,
            sender_id: None,
            principal_id: None,
        };
        let backend: Arc<dyn SessionBackend> =
            Arc::new(MetadataBackend::new(inner, vec![old_chat]));
        let tool = SessionsListTool::with_acp_sessions(backend, view);

        let result = zeroclaw_api::TOOL_LOOP_SESSION_KEY
            .scope(Some(current.clone()), tool.execute(json!({"limit": 1})))
            .await
            .unwrap();
        assert!(result.success);
        assert!(result.output.contains("channel=acp"));
        assert!(!result.output.contains("telegram__old"));
    }

    #[tokio::test]
    async fn non_acp_invocation_for_same_alias_remains_chat_only() {
        let (_acp_tmp, _store, view, current, _other, _foreign) = acp_fixture();
        let (_chat_tmp, backend) = seeded_backend();
        let tool = SessionsListTool::with_acp_sessions(backend, view);

        let result = zeroclaw_api::TOOL_LOOP_SESSION_KEY
            .scope(Some("telegram__alice".into()), tool.execute(json!({})))
            .await
            .unwrap();
        assert!(result.success);
        assert!(result.output.contains("telegram__alice"));
        assert!(!result.output.contains(&current));
    }

    #[tokio::test]
    async fn foreign_acp_uuid_is_indistinguishable_from_unknown_and_send_is_unsupported() {
        let (_acp_tmp, store, view, current, _other, foreign) = acp_fixture();
        let (_chat_tmp, backend) = test_backend();
        let history =
            SessionsHistoryTool::with_acp_sessions(backend.clone(), test_security(), view.clone());
        let send = SessionsSendTool::with_acp_sessions(backend, test_security(), view);
        let unknown = "missing-acp-session";

        zeroclaw_api::TOOL_LOOP_SESSION_KEY
            .scope(Some(current.clone()), async {
                let foreign_result = history
                    .execute(json!({"session_id": foreign}))
                    .await
                    .unwrap();
                let unknown_result = history
                    .execute(json!({"session_id": unknown}))
                    .await
                    .unwrap();
                assert!(!foreign_result.success);
                assert!(!unknown_result.success);
                assert_eq!(
                    foreign_result.error.unwrap().replace(&foreign, "<id>"),
                    unknown_result.error.unwrap().replace(unknown, "<id>")
                );

                let foreign_send = send
                    .execute(json!({"session_id": foreign, "message": "hello"}))
                    .await
                    .unwrap();
                let unknown_send = send
                    .execute(json!({"session_id": unknown, "message": "hello"}))
                    .await
                    .unwrap();
                assert!(!foreign_send.success);
                assert!(!unknown_send.success);
                assert_eq!(
                    foreign_send.error.unwrap().replace(&foreign, "<id>"),
                    unknown_send.error.unwrap().replace(unknown, "<id>")
                );

                let send_result = send
                    .execute(json!({"session_id": current, "message": "hello"}))
                    .await
                    .unwrap();
                assert!(!send_result.success);
                assert_eq!(send_result.error.unwrap(), acp_send_unsupported());
            })
            .await;

        assert_eq!(
            store
                .load_session_for_agent(&current, "rowan")
                .unwrap()
                .unwrap()
                .messages
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn uuid_shaped_chat_key_falls_back_only_when_absent_from_acp_store() {
        let (_acp_tmp, _store, view, current, _other, _foreign) = acp_fixture();
        let (_chat_tmp, backend) = test_backend();
        let chat_uuid = "44444444-4444-4444-8444-444444444444";
        backend
            .append(chat_uuid, &ChatMessage::user("uuid chat message"))
            .unwrap();
        let history = SessionsHistoryTool::with_acp_sessions(backend, test_security(), view);

        let result = zeroclaw_api::TOOL_LOOP_SESSION_KEY
            .scope(
                Some(current),
                history.execute(json!({"session_id": chat_uuid})),
            )
            .await
            .unwrap();
        assert!(result.success);
        assert!(result.output.contains("uuid chat message"));
    }

    #[tokio::test]
    async fn same_key_collision_prefers_owned_acp_and_is_listed_once() {
        let (_acp_tmp, _store, view, current, _other, _foreign) = acp_fixture();
        let (_chat_tmp, backend) = test_backend();
        backend
            .append(&current, &ChatMessage::user("colliding chat message"))
            .unwrap();
        let list = SessionsListTool::with_acp_sessions(backend.clone(), view.clone());
        let history = SessionsHistoryTool::with_acp_sessions(backend, test_security(), view);

        zeroclaw_api::TOOL_LOOP_SESSION_KEY
            .scope(Some(current.clone()), async {
                let listed = list.execute(json!({})).await.unwrap();
                assert_eq!(listed.output.matches(&current).count(), 1);

                let result = history
                    .execute(json!({"session_id": current}))
                    .await
                    .unwrap();
                assert!(result.success);
                assert!(result.output.contains("current prompt"));
                assert!(!result.output.contains("colliding chat message"));
            })
            .await;
    }

    #[tokio::test]
    async fn foreign_acp_collision_hides_chat_session_during_owned_acp_turn() {
        let (_acp_tmp, _store, view, current, _other, foreign) = acp_fixture();
        let (_chat_tmp, backend) = test_backend();
        backend
            .append(
                &foreign,
                &ChatMessage::user("colliding foreign chat message"),
            )
            .unwrap();
        let list = SessionsListTool::with_acp_sessions(backend, view);

        let result = zeroclaw_api::TOOL_LOOP_SESSION_KEY
            .scope(Some(current), list.execute(json!({})))
            .await
            .unwrap();

        assert!(result.success);
        assert!(!result.output.contains(&foreign));
        assert!(!result.output.contains("colliding foreign chat message"));
    }

    // ── SessionsMessageTool tests ──────────────────────────────────

    #[cfg(feature = "session-messages")]
    struct MessageCapturingBackend {
        inner: Arc<dyn SessionBackend>,
        messages: Mutex<Vec<SessionMessage>>,
    }

    #[cfg(feature = "session-messages")]
    impl MessageCapturingBackend {
        fn new(inner: Arc<dyn SessionBackend>) -> Self {
            Self {
                inner,
                messages: Mutex::new(Vec::new()),
            }
        }

        fn captured_messages(&self) -> Vec<SessionMessage> {
            self.messages.lock().unwrap().clone()
        }
    }

    #[cfg(feature = "session-messages")]
    impl SessionBackend for MessageCapturingBackend {
        fn load(&self, key: &str) -> Vec<ChatMessage> {
            self.inner.load(key)
        }

        fn append(&self, key: &str, msg: &ChatMessage) -> std::io::Result<()> {
            self.inner.append(key, msg)
        }

        fn remove_last(&self, key: &str) -> std::io::Result<bool> {
            self.inner.remove_last(key)
        }

        fn list_sessions(&self) -> Vec<String> {
            self.inner.list_sessions()
        }

        fn list_sessions_with_metadata(&self) -> Vec<SessionMetadata> {
            self.inner.list_sessions_with_metadata()
        }

        fn get_session_metadata(&self, session_key: &str) -> Option<SessionMetadata> {
            self.inner.get_session_metadata(session_key)
        }

        fn store_session_message(&self, message: &SessionMessage) -> std::io::Result<()> {
            self.messages.lock().unwrap().push(message.clone());
            Ok(())
        }
    }

    #[cfg(feature = "session-messages")]
    fn test_sender(tool: &SessionsMessageTool, stored_key: &str) -> SessionMessageSender {
        let backend = tool.backend.clone();
        SessionMessageSender {
            stored_key: stored_key.to_owned(),
            enqueue: Arc::new(move |message| backend.store_session_message(message)),
        }
    }

    #[cfg(feature = "session-messages")]
    #[tokio::test]
    async fn sessions_message_creates_durable_event() {
        let (_tmp, inner) = seeded_metadata_backend(vec![
            session_metadata("rpc_alice_session", Some("agent1"), None, 2),
            session_metadata("rpc_bob_session", Some("agent1"), None, 1),
        ]);
        let capturing_backend = Arc::new(MessageCapturingBackend::new(inner));
        let backend: Arc<dyn SessionBackend> = capturing_backend.clone();

        let tool =
            SessionsMessageTool::new(backend.clone(), test_security(), Some("agent1".into()));

        let result = zeroclaw_api::TOOL_LOOP_SESSION_KEY
            .scope(
                Some("alice_session".into()),
                SESSION_MESSAGE_SENDER.scope(
                    Some(test_sender(&tool, "rpc_alice_session")),
                    tool.execute(json!({
                        "target_session_id": "bob_session",
                        "message": "Hello from Alice"
                    })),
                ),
            )
            .await
            .unwrap();

        assert!(result.success);
        assert!(result.output.contains("delivery_id"));

        let captured = capturing_backend.captured_messages();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].source_session_key, "rpc_alice_session");
        assert_eq!(captured[0].target_session_key, "rpc_bob_session");
        assert_eq!(captured[0].body, "Hello from Alice");
        assert!(!captured[0].admitted);
    }

    #[cfg(feature = "session-messages")]
    #[tokio::test]
    async fn sessions_message_requires_runtime_enqueue_authority() {
        let (_tmp, inner) = seeded_metadata_backend(vec![
            session_metadata("rpc_alice_session", Some("agent1"), None, 2),
            session_metadata("rpc_bob_session", Some("agent1"), None, 1),
        ]);
        let backend = Arc::new(MessageCapturingBackend::new(inner));
        let tool =
            SessionsMessageTool::new(backend.clone(), test_security(), Some("agent1".into()));
        let result = zeroclaw_api::TOOL_LOOP_SESSION_KEY
            .scope(
                Some("alice_session".into()),
                tool.execute(json!({"target_session_id": "bob_session", "message": "hello"})),
            )
            .await
            .unwrap();
        assert!(!result.success);
        assert_eq!(
            result.error.as_deref(),
            Some(tool_msg("tool-sessions-message-error-no-session-context").as_str())
        );
        assert!(backend.captured_messages().is_empty());
    }

    #[cfg(feature = "session-messages")]
    #[tokio::test]
    async fn sessions_message_rejects_cross_alias() {
        let (_tmp, backend) = seeded_metadata_backend(vec![
            session_metadata("rpc_alice_session", Some("agent1"), None, 2),
            session_metadata("rpc_bob_session", Some("agent2"), None, 1),
        ]);

        let tool = SessionsMessageTool::new(backend, test_security(), Some("agent1".into()));

        let result = SESSION_MESSAGE_SENDER
            .scope(
                Some(test_sender(&tool, "rpc_alice_session")),
                tool.execute(json!({
                    "target_session_id": "bob_session",
                    "message": "Hello"
                })),
            )
            .await
            .unwrap();

        assert!(!result.success);
        assert_eq!(
            result.error.as_deref(),
            Some(
                tool_msg_with_args(
                    "tool-sessions-message-error-cross-alias",
                    &[("source", "agent1"), ("target", "agent2")],
                )
                .as_str()
            )
        );
    }

    #[cfg(feature = "session-messages")]
    #[tokio::test]
    async fn sessions_message_rejects_missing_source_alias() {
        let (_tmp, backend) = seeded_metadata_backend(vec![
            session_metadata("rpc_alice_session", None, None, 2),
            session_metadata("rpc_bob_session", Some("agent1"), None, 1),
        ]);

        let tool = SessionsMessageTool::new(backend, test_security(), Some("agent1".into()));

        let result = SESSION_MESSAGE_SENDER
            .scope(
                Some(test_sender(&tool, "rpc_alice_session")),
                tool.execute(json!({
                    "target_session_id": "bob_session",
                    "message": "Hello"
                })),
            )
            .await
            .unwrap();

        assert!(!result.success);
        assert_eq!(
            result.error.as_deref(),
            Some(tool_msg("tool-sessions-message-error-source-alias-missing").as_str())
        );
    }

    #[cfg(feature = "session-messages")]
    #[tokio::test]
    async fn sessions_message_validates_body_size() {
        let (_tmp, inner) = seeded_metadata_backend(vec![
            session_metadata("rpc_alice_session", Some("agent1"), None, 2),
            session_metadata("rpc_bob_session", Some("agent1"), None, 1),
        ]);
        let capturing_backend = Arc::new(MessageCapturingBackend::new(inner));
        let backend: Arc<dyn SessionBackend> = capturing_backend.clone();

        let tool = SessionsMessageTool::new(backend, test_security(), Some("agent1".into()));

        let too_large = "a".repeat(MAX_MESSAGE_BODY_BYTES + 1);

        let result = SESSION_MESSAGE_SENDER
            .scope(
                Some(test_sender(&tool, "rpc_alice_session")),
                tool.execute(json!({
                    "target_session_id": "bob_session",
                    "message": too_large
                })),
            )
            .await
            .unwrap();

        assert!(!result.success);
        let actual = (MAX_MESSAGE_BODY_BYTES + 1).to_string();
        let max = MAX_MESSAGE_BODY_BYTES.to_string();
        assert_eq!(
            result.error.as_deref(),
            Some(
                tool_msg_with_args(
                    "tool-sessions-message-error-too-large",
                    &[("actual", &actual), ("max", &max)],
                )
                .as_str()
            )
        );
        assert!(capturing_backend.captured_messages().is_empty());
    }

    #[cfg(feature = "session-messages")]
    #[tokio::test]
    async fn sessions_message_rejects_unknown_target() {
        let (_tmp, backend) = seeded_metadata_backend(vec![session_metadata(
            "alice_session",
            Some("agent1"),
            None,
            2,
        )]);

        let tool = SessionsMessageTool::new(backend, test_security(), Some("agent1".into()));

        let result = SESSION_MESSAGE_SENDER
            .scope(
                Some(test_sender(&tool, "alice_session")),
                tool.execute(json!({
                    "target_session_id": "nonexistent",
                    "message": "Hello"
                })),
            )
            .await
            .unwrap();

        assert!(!result.success);
        assert!(result.error.unwrap().contains("not found"));
    }

    #[cfg(feature = "session-messages")]
    #[tokio::test]
    async fn sessions_message_requires_session_context() {
        let (_tmp, backend) = test_backend();
        let tool = SessionsMessageTool::new(backend, test_security(), Some("agent1".into()));

        let result = tool
            .execute(json!({
                "target_session_id": "bob",
                "message": "Hello"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert_eq!(
            result.error.as_deref(),
            Some(tool_msg("tool-sessions-message-error-no-session-context").as_str())
        );
    }

    #[cfg(feature = "session-messages")]
    #[test]
    fn sessions_message_tool_name_and_schema() {
        let (_tmp, backend) = test_backend();
        let tool = SessionsMessageTool::new(backend, test_security(), None);
        assert_eq!(tool.name(), "sessions_message");
        let schema = tool.parameters_schema();
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("target_session_id"))
        );
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("message"))
        );
    }

    #[cfg(feature = "session-messages")]
    #[tokio::test]
    async fn sessions_message_rejects_source_alias_other_than_bound_agent() {
        let (_tmp, inner) = seeded_metadata_backend(vec![
            session_metadata("rpc_alice_session", Some("agent2"), None, 2),
            session_metadata("rpc_bob_session", Some("agent2"), None, 1),
        ]);
        let capturing_backend = Arc::new(MessageCapturingBackend::new(inner));
        let backend: Arc<dyn SessionBackend> = capturing_backend.clone();
        let tool = SessionsMessageTool::new(backend, test_security(), Some("agent1".into()));

        let result = SESSION_MESSAGE_SENDER
            .scope(
                Some(test_sender(&tool, "rpc_alice_session")),
                tool.execute(json!({
                    "target_session_id": "bob_session",
                    "message": "Hello"
                })),
            )
            .await
            .unwrap();

        assert!(!result.success);
        assert_eq!(
            result.error.as_deref(),
            Some(
                tool_msg_with_args(
                    "tool-sessions-message-error-source-alias-mismatch",
                    &[("bound", "agent1"), ("recorded", "agent2")],
                )
                .as_str()
            )
        );
        assert!(capturing_backend.captured_messages().is_empty());
    }

    #[cfg(feature = "session-messages")]
    #[tokio::test]
    async fn sessions_message_reports_backend_without_message_store() {
        let (_tmp, backend) = seeded_metadata_backend(vec![
            session_metadata("rpc_alice_session", Some("agent1"), None, 2),
            session_metadata("rpc_bob_session", Some("agent1"), None, 1),
        ]);
        let tool = SessionsMessageTool::new(backend, test_security(), Some("agent1".into()));

        let result = SESSION_MESSAGE_SENDER
            .scope(
                Some(test_sender(&tool, "rpc_alice_session")),
                tool.execute(json!({
                    "target_session_id": "bob_session",
                    "message": "Hello"
                })),
            )
            .await
            .unwrap();

        assert!(!result.success);
        assert_eq!(
            result.error.as_deref(),
            Some(tool_msg("tool-sessions-message-error-unsupported").as_str())
        );
    }

    #[cfg(feature = "session-messages")]
    #[tokio::test]
    async fn sessions_message_refuses_a_target_whose_turns_never_read_messages() {
        let (_tmp, inner) = seeded_metadata_backend(vec![
            session_metadata("rpc_alice_session", Some("agent1"), None, 2),
            session_metadata("gw_bob_session", Some("agent1"), None, 1),
        ]);
        let capturing_backend = Arc::new(MessageCapturingBackend::new(inner));
        let backend: Arc<dyn SessionBackend> = capturing_backend.clone();
        let tool = SessionsMessageTool::new(backend, test_security(), Some("agent1".into()));

        let result = SESSION_MESSAGE_SENDER
            .scope(
                Some(test_sender(&tool, "rpc_alice_session")),
                tool.execute(json!({
                    "target_session_id": "gw_bob_session",
                    "message": "Hello"
                })),
            )
            .await
            .unwrap();

        assert!(!result.success);
        assert_eq!(
            result.error.as_deref(),
            Some(
                tool_msg_with_args(
                    "tool-sessions-message-error-target-unsupported",
                    &[("session_id", "gw_bob_session")],
                )
                .as_str()
            )
        );
        assert!(capturing_backend.captured_messages().is_empty());
    }

    #[cfg(feature = "session-messages")]
    #[tokio::test]
    async fn sessions_message_only_addresses_the_exact_rpc_chat_id() {
        let tmp = TempDir::new().unwrap();
        let sqlite = Arc::new(
            zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(tmp.path()).unwrap(),
        );
        let tool = SessionsMessageTool::new(sqlite.clone(), test_security(), Some("agent1".into()));
        let add_session = |key: &str| {
            sqlite.append(key, &ChatMessage::user("hi")).unwrap();
            sqlite.set_session_agent_alias(key, "agent1").unwrap();
        };
        add_session("rpc_sender");
        add_session("rpc_alice");
        let send = |id: &str| {
            SESSION_MESSAGE_SENDER.scope(
                Some(test_sender(&tool, "rpc_sender")),
                tool.execute(json!({"target_session_id": id, "message": "private note"})),
            )
        };
        assert!(!send("rpc_alice").await.unwrap().success);
        add_session("rpc_rpc_alice");
        assert!(!send("rpc.alice").await.unwrap().success);
        assert!(
            sqlite
                .next_pending_session_message("rpc_rpc_alice")
                .unwrap()
                .is_none()
        );
        let sent = send("rpc_alice").await.unwrap();
        assert!(sent.success, "{:?}", sent.error);
        assert!(!sent.output.contains("rpc_rpc_alice"));
        assert!(
            sqlite
                .next_pending_session_message("rpc_alice")
                .unwrap()
                .is_none()
        );
        let pending = sqlite
            .next_pending_session_message("rpc_rpc_alice")
            .unwrap()
            .unwrap();
        assert_eq!(pending.target_session_key, "rpc_rpc_alice");
        assert!(sent.output.contains(&pending.delivery_id));
    }

    #[cfg(feature = "session-messages")]
    #[tokio::test]
    async fn sessions_message_persists_between_rpc_sessions_in_the_default_backend() {
        let tmp = TempDir::new().unwrap();
        let sqlite = Arc::new(
            zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(tmp.path()).unwrap(),
        );
        for key in ["rpc_alice", "rpc_bob"] {
            sqlite.append(key, &ChatMessage::user("hi")).unwrap();
            sqlite.set_session_agent_alias(key, "agent1").unwrap();
        }
        sqlite
            .append("alice", &ChatMessage::user("other surface"))
            .unwrap();
        sqlite
            .set_session_agent_alias("alice", "other-agent")
            .unwrap();
        let backend: Arc<dyn SessionBackend> = sqlite.clone();
        let tool = SessionsMessageTool::new(backend, test_security(), Some("agent1".into()));

        // RPC turns run under the bare session ID.
        let result = zeroclaw_api::TOOL_LOOP_SESSION_KEY
            .scope(
                Some("alice".into()),
                SESSION_MESSAGE_SENDER.scope(
                    Some(test_sender(&tool, "rpc_alice")),
                    tool.execute(json!({"target_session_id": "bob", "message": "status?"})),
                ),
            )
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        let pending = sqlite
            .next_pending_session_message("rpc_bob")
            .unwrap()
            .expect("the message waits for bob");
        assert_eq!(pending.source_session_key, "rpc_alice");
        assert_eq!(pending.body, "status?");
        assert_eq!(pending.source_agent_alias.as_deref(), Some("agent1"));
        assert!(result.output.contains(&pending.delivery_id));
    }

    #[cfg(feature = "session-messages")]
    #[test]
    fn sessions_message_is_withheld_from_restricted_principals() {
        let (_tmp, backend) = test_backend();
        let tool = SessionsMessageTool::new(backend, test_security(), None);
        assert!(tool.requires_unrestricted_principal());
    }
}
