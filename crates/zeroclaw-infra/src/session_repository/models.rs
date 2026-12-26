//! Disposable entrance DTOs. The canonical model is `session_events::catalog::Session`.
use chrono::{DateTime, Utc};
use zeroclaw_api::model_provider::ConversationMessage;

pub struct SessionTranscript {
    pub session_uuid: String,
    /// Owning principal (RFC 7141 session isolation). `None` marks an
    /// unscoped/legacy row, visible only to unscoped connections.
    pub principal_id: Option<String>,
    pub agent_alias: String,
    pub workspace_dir: String,
    pub interaction_surface: Option<String>,
    pub latest_context_input_tokens: u64,
    pub created_at: DateTime<Utc>,
    pub last_activity: DateTime<Utc>,
    pub messages: Vec<ConversationMessage>,
    /// The committed context projection identifies its synthetic trim breadcrumb.
    pub trim_breadcrumb: bool,
    /// Provider-facing retained context from the latest committed projection.
    pub retained_context: Option<Vec<ConversationMessage>>,
}

pub enum SessionRestore {
    Missing,
    Killed,
    Restorable(Box<SessionTranscript>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKillTransition {
    Marked,
    AlreadyKilled,
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionOwnership {
    Owned,
    Foreign,
    Missing,
}

/// Lightweight summary for the ACP session picker. Avoids loading the full
/// message history just to render a one-line label per session.
pub struct SessionListEntry {
    pub session_uuid: String,
    /// Owning principal (RFC 7141). `None` = unscoped/legacy row.
    pub principal_id: Option<String>,
    pub agent_alias: String,
    pub workspace_dir: String,
    pub latest_context_input_tokens: u64,
    pub created_at: DateTime<Utc>,
    pub last_activity: DateTime<Utc>,
    pub message_count: usize,
}
