//! Wire-stable request, response and notification payload types for the
//! daemon RPC.
//!
//! Every type here is plain data: serde derives, no runtime handles, no
//! I/O. Types whose fields are owned by the runtime (cron jobs, doctor
//! diagnostics, skill frontmatter, quickstart descriptors) stay in
//! `zeroclaw_runtime::rpc::types`, which re-exports this module so
//! `use zeroclaw_runtime::rpc::types::*` keeps resolving every name.

use serde::{Deserialize, Serialize};
use serde_json::Value;

// ── Re-exports: foundation-crate types that appear on the wire ────────

pub use zeroclaw_api::memory_traits::{MemoryCategory, MemoryEntry};
pub use zeroclaw_api::runtime_status::{
    RuntimeConfigKind, RuntimeShellFamily, RuntimeShellProfile,
};
pub use zeroclaw_config::cost::types::CostSummary;
pub use zeroclaw_config::presets::BuilderSubmission;
pub use zeroclaw_config::traits::{ConfigFieldEntry, PropKind};

// ── Derive helper ────────────────────────────────────────────────────

macro_rules! rpc_type {
    (
        $(#[$meta:meta])*
        pub struct $name:ident { $($body:tt)* }
    ) => {
        #[derive(Debug, Clone, Serialize, Deserialize)]
        #[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
        #[serde(rename_all = "snake_case")]
        $(#[$meta])*
        pub struct $name { $($body)* }
    };
    (
        $(#[$meta:meta])*
        pub enum $name:ident { $($body:tt)* }
    ) => {
        #[derive(Debug, Clone, Serialize, Deserialize)]
        #[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
        #[serde(rename_all = "snake_case")]
        $(#[$meta])*
        pub enum $name { $($body)* }
    };
}

// ══════════════════════════════════════════════════════════════════════
// ── Core ─────────────────────────────────────────────────────────────
// ══════════════════════════════════════════════════════════════════════

rpc_type! {
    pub struct InitializeParams {
        #[serde(default = "default_protocol_version")]
        pub protocol_version: u64,
        /// TUI ID from a previous connection (reconnection).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tui_id: Option<String>,
        /// HMAC signature proving ownership of the claimed TUI ID.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tui_sig: Option<String>,
        /// Shell environment from the TUI process, used to forward the user's
        /// real env (PATH, credentials, etc.) to subprocesses spawned by the
        /// daemon on their behalf. Omitted by older clients; defaults to empty.
        #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
        pub env: std::collections::HashMap<String, String>,
        #[serde(
            default,
            rename = "clientCapabilities",
            skip_serializing_if = "Option::is_none"
        )]
        pub client_capabilities: Option<serde_json::Value>,
        /// Explicit credential for authentication (a native pairing token
        /// or an OIDC access token). Wins over the transport-intrinsic
        /// peer credential when present.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub auth_token: Option<String>,
        /// Which configured provider verifies `auth_token` (e.g. `native`,
        /// `oidc.corp`). Defaults to `native`. Selection is explicit and
        /// final: the selected provider's denial never falls through to
        /// another provider.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub auth_provider: Option<String>,
    }
}

fn default_protocol_version() -> u64 {
    crate::RPC_PROTOCOL_VERSION
}

rpc_type! {
    /// Command identity and accepted tokens advertised to an RPC client.
    pub struct CommandDescriptor {
        pub id: String,
        pub name: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub aliases: Vec<String>,
    }
}

rpc_type! {
    pub struct InitializeResult {
        pub protocol_version: u64,
        pub server_version: String,
        /// OS process ID of the daemon serving this connection.
        pub server_pid: u32,
        /// Assigned TUI session UID.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tui_id: Option<String>,
        /// HMAC signature for reconnection. Pass back in next initialize.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tui_sig: Option<String>,
        /// Supported RPC method names (e.g. "session/prompt", "memory/list").
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub capabilities: Vec<String>,
        /// Configured auth provider selection keys (e.g. `native`,
        /// `peercred`, `oidc.corp`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub auth_methods: Vec<String>,
        /// Canonical principal id this connection is bound to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub principal_id: Option<String>,
        /// Shared command catalogue entries available on the TUI surface.
        ///
        /// Always serialized so a new daemon's authoritative empty catalogue
        /// remains distinguishable from an older daemon that predates this
        /// field.
        #[serde(default)]
        pub commands: Vec<CommandDescriptor>,
    }
}

rpc_type! {
    pub struct StatusResult {
        pub server_version: String,
        pub protocol_version: u64,
        pub active_sessions: usize,
        pub session_ids: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub config_dir: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub config_file: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub config_kind: Option<RuntimeConfigKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub local_ipc_endpoint: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub shell_profile: Option<RuntimeShellProfile>,
    }
}

// Health: no params, result is `Value` from `health::snapshot_json()`.

rpc_type! {
    pub struct DoctorSummary {
        pub ok: usize,
        pub warnings: usize,
        pub errors: usize,
    }
}

// ══════════════════════════════════════════════════════════════════════
// ── Auth ─────────────────────────────────────────────────────────────
// ══════════════════════════════════════════════════════════════════════

rpc_type! {
    /// Request parameters for device-bound OIDC refresh and sign-out calls.
    ///
    /// Device identity is derived strictly from the transport's mTLS peer
    /// certificate, never from request parameters, so unknown fields are
    /// rejected on the wire.
    #[serde(deny_unknown_fields)]
    pub struct OidcDeviceAuthParams {
        /// Configured OIDC auth provider selection key (for example `oidc.corp`).
        pub auth_provider: String,
    }
}

/// Response payload for a device-bound OIDC access token refresh.
#[derive(Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub struct OidcRefreshResult {
    /// Fresh OIDC access token issued for the mTLS-bound device.
    pub access_token: String,
    /// Access token lifetime in seconds, when supplied by the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in: Option<u64>,
}

impl std::fmt::Debug for OidcRefreshResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OidcRefreshResult")
            .field("access_token", &"<redacted>")
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

rpc_type! {
    /// Empty acknowledgment object returned when a device-bound OIDC sign-out
    /// completes.
    pub struct OidcSignOutResult {}
}

// ══════════════════════════════════════════════════════════════════════
// ── TUI ──────────────────────────────────────────────────────────────
// ══════════════════════════════════════════════════════════════════════

rpc_type! {
    pub struct TuiListEntry {
        pub tui_id: String,
        /// RFC 3339 timestamp (for gateway API / web frontend).
        pub connected_at: String,
        /// Unix epoch seconds (for TUI client relative-time display
        /// without requiring chrono).
        pub connected_at_unix: i64,
        pub peer_label: String,
        /// Transport protocol: `"unix"` or `"wss"`.
        pub transport: String,
    }
}

rpc_type! {
    pub struct TuiListResult {
        pub tuis: Vec<TuiListEntry>,
    }
}

// ══════════════════════════════════════════════════════════════════════
// ── Sessions ─────────────────────────────────────────────────────────
// ══════════════════════════════════════════════════════════════════════

rpc_type! {
    /// Shared param for methods that only need a session ID:
    /// `session/close`, `session/cancel`, `session/messages`,
    /// `session/state`.
    pub struct SessionIdParams {
        pub session_id: String,
    }
}

rpc_type! {
    /// Parameters for deleting a session from a selected storage domain.
    pub struct SessionDeleteParams {
        pub session_id: String,
        /// Optional storage domain for `session/delete`. A live session
        /// supplies its canonical domain. If omitted for a reaped session,
        /// a uniquely resolved Chat or ACP domain is used; ambiguous or
        /// missing sessions are refused according to ownership policy.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub chat_mode: Option<ChatMode>,
    }
}

rpc_type! {
    #[derive(PartialEq, Eq)]
    pub enum ChatMode {
        Chat,
        Acp,
    }
}

rpc_type! {
    pub struct SessionNewResult {
        pub session_id: String,
        pub agent_alias: String,
        pub message_count: usize,
        pub workspace_dir: String,
    }
}

rpc_type! {
    pub struct SessionCloseResult {
        pub session_id: String,
        pub closed: bool,
    }
}

rpc_type! {
    pub struct SessionKillParams {
        pub session_id: String,
    }
}

rpc_type! {
    pub struct SessionKillResult {
        pub session_id: String,
        pub killed: bool,
    }
}

rpc_type! {
    pub struct SessionPromptParams {
        pub session_id: String,
        pub prompt: String,
        /// Optional client-local turn identity echoed by `TurnComplete`.
        /// Older clients omit this field and retain session-scoped behavior.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub client_turn_generation: Option<u64>,
        /// Inline file attachments. Processed identically to `file/attach`
        /// entries — markers are appended to the prompt before the turn runs.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub attachments: Vec<FileEntry>,
    }
}

rpc_type! {
    /// The outcome of a prompt turn inside the daemon. It is not what the
    /// request form of `session/prompt` answers; that reply is
    /// [`SessionPromptAck`].
    pub struct SessionPromptResult {
        pub session_id: String,
        pub stop_reason: String,
        pub content: String,
    }
}

rpc_type! {
    /// The reply to the request form of `session/prompt`: an empty object,
    /// sent once the turn has ended. The turn's text and outcome arrive on
    /// the `turn_complete` `session/update` notification, not in this reply.
    pub struct SessionPromptAck {}
}

rpc_type! {
    pub struct SessionConfigureParams {
        pub session_id: String,
        #[serde(default)]
        pub overrides: SessionOverrides,
    }
}

rpc_type! {
    pub struct SessionConfigureResult {
        pub session_id: String,
        pub overrides: SessionOverrides,
    }
}

rpc_type! {
    pub struct SessionCancelResult {
        pub session_id: String,
        pub cancelled: bool,
    }
}

rpc_type! {
    /// `session/steer` params: a message folded into the session's running
    /// turn as its own user turn before the next model round.
    pub struct SessionSteerParams {
        pub session_id: String,
        pub content: String,
    }
}

rpc_type! {
    pub struct SessionSteerResult {
        pub session_id: String,
        pub accepted: bool,
    }
}

rpc_type! {
    /// `session/append` params: an assistant message written to the session
    /// transcript without running a turn.
    pub struct SessionAppendParams {
        pub session_id: String,
        pub content: String,
    }
}

rpc_type! {
    pub struct SessionAppendResult {
        pub session_id: String,
        /// Persisted transcript length after the append.
        pub message_count: usize,
    }
}

rpc_type! {
    pub struct SessionRenameParams {
        pub session_id: String,
        pub name: String,
    }
}

rpc_type! {
    pub struct SessionRenameResult {
        pub session_id: String,
        pub name: String,
    }
}

rpc_type! {
    /// `session/run-once` params: create a session, run one prompt, and
    /// close the session, in one call. The turn streams `session/update`
    /// notifications like `session/prompt`; the response carries the final
    /// result. Requires `sessions:create`, `sessions:execute`, and
    /// `sessions:update` (for close). If cleanup is refused after a completed
    /// turn, the response reports that failure; the turn is not replayed.
    pub struct SessionRunOnceParams {
        pub agent_alias: String,
        pub prompt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cwd: Option<String>,
        /// Caller-chosen id for the transient session. A fresh id is minted
        /// when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub exclude_memory: Option<bool>,
    }
}

rpc_type! {
    pub struct SessionRunOnceResult {
        pub session_id: String,
        pub stop_reason: String,
        pub content: String,
        /// Turn usage totals, as carried on the terminal `TurnComplete`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub usage: Option<TurnUsageTotals>,
    }
}

rpc_type! {
    /// `session/reload_context` result. A live session keeps the personality
    /// files (`AGENTS.md`, `SOUL.md`, ...) it read on its first turn, so edits
    /// don't invalidate the provider prompt cache mid-conversation. This call
    /// re-reads them for one session.
    pub struct SessionReloadContextResult {
        pub session_id: String,
        /// False when the session has no live agent; its next turn rebuilds
        /// from the files on disk anyway.
        pub live: bool,
        /// True when the re-read text differs from the live agent's snapshot.
        /// The next request may reuse less of the provider's cache.
        pub changed: bool,
    }
}

rpc_type! {
    pub struct SessionGitBranchResult {
        pub session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub branch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub hash: Option<String>,
    }
}

rpc_type! {
    pub struct SessionListParams {
        /// Full-text search query. When present, only sessions whose message
        /// content matches (via FTS5) are returned.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub query: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub limit: Option<usize>,
        /// When true, only sessions with a turn in flight are returned: an
        /// RPC session with a live turn, or a gateway/channel session whose
        /// durable state is `running`. Absent or false lists every session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub running: Option<bool>,
    }
}

rpc_type! {
    pub struct SessionListResult {
        pub sessions: Vec<SessionEntry>,
    }
}

rpc_type! {
    pub struct SessionEntry {
        pub session_id: String,
        pub session_key: String,
        pub created_at: String,
        pub last_activity: String,
        pub message_count: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent_alias: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub channel_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub name: Option<String>,
    }
}

rpc_type! {
    pub struct SessionMessagesResult {
        pub session_id: String,
        pub messages: Vec<MessageEntry>,
        /// Total projected entries for this session. Lets the TUI know how
        /// many pages remain before it reaches the head.
        #[serde(default)]
        pub total: usize,
        /// Index of the first entry in `messages` relative to the
        /// full projected history. Pair with `total` to compute
        /// "page N of M" / "load older" affordances.
        #[serde(default)]
        pub start: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub next_cursor: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub has_older: Option<bool>,
    }
}

rpc_type! {
    pub struct SessionMessagesParams {
        pub session_id: String,
        #[serde(default)]
        pub limit: Option<usize>,
        #[serde(default)]
        pub before_index: Option<usize>,
        /// Presence of this field opts into bounded ACP cursor pagination.
        /// `null` requests the newest page; a string continues a walk.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cursor: Option<String>,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum MessageEntryKind {
    #[default]
    Message,
    ToolCall,
    ToolResult,
}

rpc_type! {
    pub struct MessageEntry {
        pub role: String,
        pub content: String,
        #[serde(default)]
        pub kind: MessageEntryKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tool_call_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tool_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tool_input: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tool_output: Option<String>,
        /// RFC 3339 store time, absent when the backend cannot supply it.
        /// ACP prompts use the turn start; subsequent rows use finalization.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub created_at: Option<String>,
    }
}

rpc_type! {
    pub struct SessionStateResult {
        pub session_id: String,
        pub state: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub turn_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub turn_started_at: Option<String>,
        /// Authoritative live-session TodoWrite plan. Older/persisted
        /// sessions omit this field because they have no runtime plan owner.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub plan: Option<Vec<zeroclaw_api::plan::PlanEntry>>,
        /// Active ACP TodoWrite plan-persistence failure state for the live
        /// session. Omitted when durable plan storage is healthy or no failure
        /// is active, so clients resynchronizing after notification loss can
        /// recover or clear failure notices without a new RPC method.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub plan_persistence: Option<PlanPersistenceState>,
    }
}

rpc_type! {
    pub struct SessionDeleteResult {
        pub session_id: String,
        pub deleted: bool,
    }
}

// ══════════════════════════════════════════════════════════════════════
// ── Memory ───────────────────────────────────────────────────────────
// ══════════════════════════════════════════════════════════════════════

rpc_type! {
    /// Params for `memory/list`. Consolidates gateway `MemoryQuery` (list mode).
    pub struct MemoryListParams {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub category: Option<String>,
        /// Session filter. As in `memory/store`, `sanitize_session_key` preserves
        /// Unicode alphanumeric characters, `_`, and `-`. It replaces all other
        /// characters with `_`. For example, `project.1` and `project_1` share
        /// the same filter value.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent: Option<String>,
        /// Memory plane: `"private"` (the caller's own; the default for every
        /// authenticated principal) or `"shared"` (honoured only for callers
        /// with the admin bypass, audited).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub plane: Option<String>,
    }
}

rpc_type! {
    pub struct MemoryListResult {
        #[cfg_attr(feature = "schema-export", schemars(with = "Vec<serde_json::Value>"))]
        pub entries: Vec<MemoryEntry>,
        pub count: usize,
    }
}

rpc_type! {
    /// Params for `memory/search`. Consolidates gateway `MemoryQuery` (search mode).
    pub struct MemorySearchParams {
        pub query: String,
        #[serde(default = "default_search_limit")]
        pub limit: usize,
        /// Session filter. As in `memory/store`, `sanitize_session_key` preserves
        /// Unicode alphanumeric characters, `_`, and `-`. It replaces all other
        /// characters with `_`. For example, `project.1` and `project_1` share
        /// the same filter value.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub since: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub until: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent: Option<String>,
        /// Memory plane; see `MemoryListParams::plane`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub plane: Option<String>,
    }
}

fn default_search_limit() -> usize {
    10
}

rpc_type! {
    pub struct MemorySearchResult {
        #[cfg_attr(feature = "schema-export", schemars(with = "Vec<serde_json::Value>"))]
        pub entries: Vec<MemoryEntry>,
        pub count: usize,
    }
}

rpc_type! {
    /// `memory/get` params — fetch one entry's full content by key.
    pub struct MemoryGetParams {
        pub key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent: Option<String>,
        /// Memory plane; see `MemoryListParams::plane`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub plane: Option<String>,
    }
}

rpc_type! {
    /// `memory/get` result. `entry` carries the full content
    /// the Memory pane only renders inside the detail modal —
    /// list rows store preview-only data.
    pub struct MemoryGetResult {
        #[cfg_attr(feature = "schema-export", schemars(with = "Option<serde_json::Value>"))]
        pub entry: Option<MemoryEntry>,
    }
}

rpc_type! {
    /// Params for `memory/store`. Consolidates gateway `MemoryStoreBody`.
    pub struct MemoryStoreParams {
        pub key: String,
        pub content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub category: Option<String>,
        /// Session ID stored with the entry. `sanitize_session_key` preserves
        /// Unicode alphanumeric characters, `_`, and `-`. It replaces all other
        /// characters with `_`. For example, `project.1` and `project_1` share
        /// the same session scope.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent: Option<String>,
        /// Memory plane; see `MemoryListParams::plane`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub plane: Option<String>,
    }
}

rpc_type! {
    pub struct MemoryStoreResult {
        pub key: String,
        pub stored: bool,
    }
}

rpc_type! {
    /// Params for `memory/delete`. Consolidates gateway `MemoryDeleteQuery`.
    pub struct MemoryDeleteParams {
        pub key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent: Option<String>,
        /// Memory plane; see `MemoryListParams::plane`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub plane: Option<String>,
    }
}

rpc_type! {
    pub struct MemoryDeleteResult {
        pub key: String,
        pub deleted: bool,
    }
}

// ══════════════════════════════════════════════════════════════════════
// ── Cron ─────────────────────────────────────────────────────────────
// ══════════════════════════════════════════════════════════════════════
rpc_type! {
    pub struct CronIdParams {
        pub id: String,
    }
}

rpc_type! {
    /// Params for `cron/patch`. Consolidates gateway `CronPatchBody`.
    pub struct CronPatchParams {
        pub id: String,
        pub agent: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub schedule: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tz: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub clear_tz: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub command: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub prompt: Option<String>,
    }
}

rpc_type! {
    pub struct CronDeleteResult {
        pub id: String,
        pub deleted: bool,
    }
}

rpc_type! {
    pub struct CronRunsParams {
        pub id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub limit: Option<u32>,
    }
}

rpc_type! {
    pub struct CronTriggerResult {
        pub id: String,
        pub success: bool,
        pub status: String,
        pub output: String,
        pub duration_ms: i64,
        pub started_at: String,
        pub finished_at: String,
    }
}

// ══════════════════════════════════════════════════════════════════════
// ── Config ───────────────────────────────────────────────────────────
// ══════════════════════════════════════════════════════════════════════

rpc_type! {
    pub struct ConfigGetParams {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub prop: Option<String>,
    }
}

rpc_type! {
    /// Returned when `config/get` is called with a specific `prop`.
    pub struct ConfigGetPropResult {
        pub prop: String,
        pub value: String,
    }
}

// Full config read returns `Value` (masked) — inherently untyped.

rpc_type! {
    /// Value is polymorphic: a JSON string passes through as-is (backward
    /// compat); any other JSON type is coerced via `coerce_for_set_prop`.
    pub struct ConfigSetParams {
        pub prop: String,
        pub value: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub comment: Option<String>,
    }
}

rpc_type! {
    pub struct ConfigSetResult {
        pub prop: String,
        pub set: bool,
        /// Exact publication committed by this request, when available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub revision: Option<PublishedConfigRevision>,
    }
}

rpc_type! {
    /// An ordered batch of `config/set` entries committed as one unit: every
    /// entry is staged on a single working copy in order (a later entry for
    /// the same prop wins), and the result is saved and installed once, or
    /// not at all. Must contain at least one entry and at most the
    /// dispatcher's batch cap (256); either bound violated is `INVALID_PARAMS`.
    pub struct ConfigSetManyParams {
        pub sets: Vec<ConfigSetParams>,
    }
}

rpc_type! {
    pub struct ConfigSetManyResult {
        /// The props written, in request order.
        pub props: Vec<String>,
        pub set: bool,
    }
}

rpc_type! {
    pub struct ConfigValidateResult {
        pub valid: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub error: Option<String>,
    }
}

rpc_type! {
    pub struct ConfigReloadResult {
        pub reloading: bool,
    }
}

rpc_type! {
    pub struct ConfigListParams {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub prefix: Option<String>,
    }
}

rpc_type! {
    pub struct ConfigListResult {
        #[cfg_attr(feature = "schema-export", schemars(with = "Vec<serde_json::Value>"))]
        pub entries: Vec<ConfigFieldEntry>,
    }
}

rpc_type! {
    pub struct ConfigDeleteParams {
        pub prop: String,
    }
}

rpc_type! {
    pub struct ConfigDeleteResult {
        pub prop: String,
        pub deleted: bool,
        /// Exact publication committed by this request, when available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub revision: Option<PublishedConfigRevision>,
    }
}

rpc_type! {
    pub struct ConfigMapKeysParams {
        pub path: String,
    }
}

rpc_type! {
    pub struct ConfigMapKeysResult {
        pub path: String,
        pub keys: Vec<String>,
    }
}

rpc_type! {
    pub struct ConfigResolveAliasSourceParams {
        pub source: zeroclaw_config::traits::AliasSource,
    }
}

rpc_type! {
    pub struct ConfigResolveAliasSourceResult {
        pub source: zeroclaw_config::traits::AliasSource,
        pub values: Vec<String>,
    }
}

rpc_type! {
    pub struct ConfigMapKeyCreateParams {
        pub path: String,
        pub key: String,
    }
}

rpc_type! {
    pub struct ConfigMapKeyCreateResult {
        pub path: String,
        pub key: String,
        pub created: bool,
        /// Exact publication committed by this request, when available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub revision: Option<PublishedConfigRevision>,
    }
}

rpc_type! {
    pub struct ConfigMapKeyDeleteParams {
        pub path: String,
        pub key: String,
    }
}

rpc_type! {
    pub struct ConfigMapKeyDeleteResult {
        pub path: String,
        pub key: String,
        pub deleted: bool,
        /// Exact publication committed by this request, when available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub revision: Option<PublishedConfigRevision>,
    }
}

rpc_type! {
    pub struct ConfigMapKeyRenameParams {
        pub path: String,
        pub from: String,
        pub to: String,
    }
}

rpc_type! {
    pub struct ConfigMapKeyRenameResult {
        pub path: String,
        pub from: String,
        pub to: String,
        pub renamed: bool,
        #[serde(default)]
        pub rewritten: usize,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub warnings: Vec<String>,
    }
}

rpc_type! {
    /// Owned wire representation of a [`zeroclaw_config::traits::MapKeySection`].
    /// The upstream type uses `&'static str` fields that can't round-trip
    /// through `Deserialize`, so this owned copy serves as the wire format.
    pub struct ConfigTemplateEntry {
        pub path: String,
        pub kind: zeroclaw_config::traits::MapKeyKind,
        pub value_type: String,
        pub description: String,
    }
}

impl From<zeroclaw_config::traits::MapKeySection> for ConfigTemplateEntry {
    fn from(s: zeroclaw_config::traits::MapKeySection) -> Self {
        Self {
            path: s.path.to_string(),
            kind: s.kind,
            value_type: s.value_type.to_string(),
            description: s.description.to_string(),
        }
    }
}

rpc_type! {
    pub struct ConfigTemplatesResult {
        pub templates: Vec<ConfigTemplateEntry>,
    }
}

// ══════════════════════════════════════════════════════════════════════
// ── Config publication and application ───────────────────────────────
// ══════════════════════════════════════════════════════════════════════

/// The live-config publication a mutating `config/*` call committed. The
/// runtime's application ledger keys its records by this value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct PublishedConfigRevision {
    pub epoch: String,
    pub sequence: u64,
}

impl From<zeroclaw_config::live::ConfigRevision> for PublishedConfigRevision {
    fn from(revision: zeroclaw_config::live::ConfigRevision) -> Self {
        Self {
            epoch: revision.epoch().to_string(),
            sequence: revision.sequence(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub enum ConfigApplicationTarget {
    /// Scoped to the publication epoch in the enclosing revision.
    Daemon,
    Session {
        id: String,
        generation: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub enum ConfigApplicationOutcome {
    Pending,
    AppliedLive,
    QueuedForReload,
    Rejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub enum ConfigApplicationReason {
    AwaitingAcknowledgement,
    DaemonReloadRequired,
    ChangeScopeUnavailable,
    TargetRetired,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct ConfigApplicationRecord {
    /// Canonical field/key components. A dotted map key is one component.
    pub path: Vec<String>,
    pub target: ConfigApplicationTarget,
    pub revision: PublishedConfigRevision,
    pub outcome: ConfigApplicationOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<ConfigApplicationReason>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct ConfigApplicationStatus {
    pub published_revision: PublishedConfigRevision,
    /// Latest observed changes/attempts, not every subsystem's startup state.
    pub records: Vec<ConfigApplicationRecord>,
    pub record_limit: usize,
    pub truncated: bool,
}

// ══════════════════════════════════════════════════════════════════════
// ── Agents ───────────────────────────────────────────────────────────
// ══════════════════════════════════════════════════════════════════════

rpc_type! {
    pub struct AgentEntry {
        pub alias: String,
        pub enabled: bool,
        pub channels: Vec<String>,
    }
}

rpc_type! {
    pub struct AgentsListResult {
        pub agents: Vec<AgentEntry>,
    }
}

rpc_type! {
    pub struct AgentStatusEntry {
        pub alias: String,
        pub enabled: bool,
        /// Current configured profile, not a running session's retained generation.
        /// Absent when no configured runtime profile resolves for this agent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub runtime_profile: Option<String>,
        #[serde(default)]
        pub live_sessions: usize,
        #[serde(default)]
        pub persisted_sessions: usize,
        #[serde(default)]
        pub channels: Vec<String>,
    }
}

rpc_type! {
    pub struct AgentsStatusResult {
        pub agents: Vec<AgentStatusEntry>,
    }
}

rpc_type! {
    pub struct AgentDeleteParams {
        pub alias: String,
    }
}

rpc_type! {
    pub struct AgentDeletePreviewResult {
        pub alias: String,
        pub allowed: bool,
        pub blockers: Vec<String>,
        pub scrubs: Vec<String>,
        pub owned_state: Vec<String>,
    }
}

rpc_type! {
    pub struct AgentDeleteResult {
        pub alias: String,
        pub deleted: bool,
        pub scrubbed: usize,
        pub warnings: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub error: Option<String>,
    }
}

// ══════════════════════════════════════════════════════════════════════
// ── Cost ─────────────────────────────────────────────────────────────
// ══════════════════════════════════════════════════════════════════════

rpc_type! {
    /// Params for `cost/query`. Consolidates gateway `CostQuery`.
    pub struct CostQueryParams {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub from: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub to: Option<String>,
    }
}

// Result is `CostSummary` directly (already Serialize).

// ══════════════════════════════════════════════════════════════════════
// ── Skills ───────────────────────────────────────────────────────────
// ══════════════════════════════════════════════════════════════════════

rpc_type! {
    /// Wire representation of a skill bundle. Consolidates gateway `BundleEntry`.
    pub struct SkillBundleEntry {
        pub alias: String,
        pub directory: String,
        pub include: Vec<String>,
        pub exclude: Vec<String>,
    }
}

rpc_type! {
    pub struct SkillsBundlesResult {
        pub bundles: Vec<SkillBundleEntry>,
    }
}

rpc_type! {
    pub struct SkillsListParams {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub bundle: Option<String>,
    }
}

rpc_type! {
    pub struct AgentSkillEntry {
        pub name: String,
        pub description: String,
        /// `"built-in"` | `"workspace"` | `"open-skills"` | `"plugin"` |
        /// `"bundle"`.
        pub origin: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub plugin: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub bundle: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub directory: Option<String>,
        pub editable: bool,
        /// Lower-precedence same-name skills this one shadows. Empty normally;
        /// additive so old clients ignore it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub shadowed: Vec<ShadowedSkillEntry>,
    }
}

rpc_type! {
    /// A lower-precedence same-name skill shadowed by a winning skill
    pub struct ShadowedSkillEntry {
        pub name: String,
        /// `"workspace"` | `"open-skills"` | `"plugin"` | `"bundle"`.
        pub origin: String,
    }
}

rpc_type! {
    /// A candidate skill the audited resolver dropped (security audit failed,
    /// unauditable, or manifest parse error)
    pub struct DroppedSkillEntry {
        pub name: String,
        pub origin: String,
        /// `"audit_findings"` | `"audit_error"` | `"manifest_parse_error"`.
        pub reason_kind: String,
        /// Human-readable detail (the audit summary / error text).
        pub reason: String,
        /// True when the secure-default script policy is the blocker, so the
        /// dashboard can surface the `skills.allow_scripts = true` remediation
        /// without parsing `reason`. Additive; old clients ignore it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub scripts_blocked: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub directory: Option<String>,
    }
}

rpc_type! {
    pub struct AgentSkillsResult {
        pub agent: String,
        pub skills: Vec<AgentSkillEntry>,
        /// Audit-dropped candidates the resolver skipped. Empty normally;
        /// additive so old clients ignore it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub dropped: Vec<DroppedSkillEntry>,
    }
}

rpc_type! {
    pub struct SkillsReadParams {
        pub bundle: String,
        pub name: String,
    }
}

rpc_type! {
    pub struct SkillsWriteResult {
        pub bundle: String,
        pub name: String,
        pub written: bool,
    }
}

rpc_type! {
    pub struct SkillsDeleteParams {
        pub bundle: String,
        pub name: String,
    }
}

rpc_type! {
    pub struct SkillsDeleteResult {
        pub bundle: String,
        pub name: String,
        pub deleted: bool,
    }
}

// ══════════════════════════════════════════════════════════════════════
// ── Personality ──────────────────────────────────────────────────────
// ══════════════════════════════════════════════════════════════════════

rpc_type! {
    pub struct PersonalityListParams {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent: Option<String>,
    }
}

rpc_type! {
    /// Consolidates gateway `PersonalityIndexEntry`.
    pub struct PersonalityFileEntry {
        pub filename: String,
        pub exists: bool,
        #[serde(default)]
        pub size: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub mtime_ms: Option<i64>,
    }
}

rpc_type! {
    /// Consolidates gateway `PersonalityIndex`.
    pub struct PersonalityListResult {
        pub files: Vec<PersonalityFileEntry>,
        pub max_chars: usize,
    }
}

rpc_type! {
    pub struct PersonalityGetParams {
        pub agent: String,
        pub filename: String,
    }
}

rpc_type! {
    /// Consolidates gateway `PersonalityFileResponse`.
    pub struct PersonalityGetResult {
        pub filename: String,
        #[serde(default)]
        pub content: Option<String>,
        pub exists: bool,
        #[serde(default)]
        pub truncated: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub mtime_ms: Option<i64>,
    }
}

rpc_type! {
    pub struct PersonalityPutParams {
        pub agent: String,
        pub filename: String,
        pub content: String,
    }
}

rpc_type! {
    /// Consolidates gateway `PersonalityPutResponse`.
    pub struct PersonalityPutResult {
        pub bytes_written: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub mtime_ms: Option<i64>,
    }
}

rpc_type! {
    pub struct PersonalityTemplatesParams {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent: Option<String>,
    }
}

rpc_type! {
    /// Consolidates gateway `TemplateFile`.
    pub struct TemplateFileEntry {
        pub filename: String,
        pub content: String,
    }
}

rpc_type! {
    /// Consolidates gateway `TemplateResponse`.
    pub struct PersonalityTemplatesResult {
        pub preset: String,
        pub files: Vec<TemplateFileEntry>,
    }
}

// ══════════════════════════════════════════════════════════════════════
// ── Config introspection (sections, catalog, status) ─────────────────
// ══════════════════════════════════════════════════════════════════════

rpc_type! {
    /// Consolidates gateway `CatalogModelProvider`.
    pub struct CatalogModelProvider {
        pub name: String,
        pub display_name: String,
        pub local: bool,
    }
}

rpc_type! {
    /// Consolidates gateway `CatalogResponse`.
    pub struct CatalogResponse {
        pub model_providers: Vec<CatalogModelProvider>,
    }
}

rpc_type! {
    pub struct CatalogModelsParams {
        /// Accepts `model_provider` or aliased `provider` (gateway compat).
        #[serde(alias = "provider")]
        pub model_provider: String,
    }
}

rpc_type! {
    /// Consolidates gateway `ModelsResponse`.
    pub struct CatalogModelsResult {
        pub model_provider: String,
        pub models: Vec<String>,
        /// Optional pricing data keyed by model id. Populated when the
        /// provider's `/models` endpoint returns pricing (Kilo Gateway,
        /// OpenRouter, etc.). Absent for catalog fallbacks without pricing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub pricing: Option<std::collections::HashMap<String, zeroclaw_api::model_provider::ModelPricing>>,
        pub local: bool,
        pub live: bool,
    }
}

rpc_type! {
    /// A config section entry for the dashboard sidebar / TUI section list.
    pub struct ConfigSectionEntry {
        pub key: String,
        pub label: String,
        pub help: String,
        pub has_picker: bool,
        pub completed: bool,
        /// Whether the section currently has enough usable config for the
        /// first-run path.
        #[serde(default)]
        pub ready: bool,
        /// Display group for the dashboard sidebar.
        #[serde(default)]
        pub group: String,
        /// Stable locale-independent group identifier.
        #[serde(default)]
        pub group_key: String,
        /// `true` when this section is part of the canonical Quickstart list.
        #[serde(default)]
        pub is_quickstart: bool,
        /// Editor shape (direct form / one-tier alias map / typed-family map /
        /// backend picker).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub shape: Option<zeroclaw_config::sections::SectionShape>,
        #[serde(default)]
        pub cost_category: String,
    }
}

rpc_type! {
    /// Response for `config/sections`.
    pub struct ConfigSectionsResult {
        pub sections: Vec<ConfigSectionEntry>,
    }
}

rpc_type! {
    /// Config readiness status for the dashboard/TUI.
    pub struct ConfigStatusResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub application: Option<ConfigApplicationStatus>,
        pub needs_quickstart: bool,
        pub reason: String,
        pub has_partial_state: bool,
        pub missing: Vec<String>,
    }
}

rpc_type! {
    /// Consolidates gateway `PickerItem`.
    pub struct PickerItem {
        pub key: String,
        pub label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub badge: Option<String>,
    }
}

rpc_type! {
    /// Consolidates gateway `PickerResponse`.
    pub struct PickerResponse {
        pub section: String,
        pub items: Vec<PickerItem>,
        pub help: String,
    }
}

rpc_type! {
    pub struct SectionSelectParams {
        pub section: String,
        pub key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub alias: Option<String>,
    }
}

rpc_type! {
    /// Consolidates gateway `SelectItemResponse`.
    pub struct SelectItemResponse {
        pub fields_prefix: String,
        pub created: bool,
    }
}

// ══════════════════════════════════════════════════════════════════════
// ── File attachments ─────────────────────────────────────────────────
// ══════════════════════════════════════════════════════════════════════

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
/// Source hint for how the client obtained the file.
pub enum FileSource {
    Clipboard,
    #[default]
    File,
}

rpc_type! {
    /// A single file entry in a `file/attach` request. Either `path` (daemon
    /// reads from local disk — Unix socket only) or `data_b64` (client sends
    /// base64-encoded bytes) must be present.
    pub struct FileEntry {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub data_b64: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub filename: Option<String>,
        /// Advisory only, retained for wire compatibility. The image/document
        /// marker decision is made from the filename and payload bytes via the
        /// canonical provider-loadable contract, never from this field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub mime_type: Option<String>,
        #[serde(default)]
        pub source: FileSource,
    }
}

rpc_type! {
    pub struct FileAttachParams {
        pub session_id: String,
        pub files: Vec<FileEntry>,
    }
}

rpc_type! {
    /// Result for a single file in a `file/attach` response.
    pub struct FileEntryResult {
        pub ref_id: String,
        pub marker: String,
        pub workspace_path: String,
        pub size_bytes: u64,
        pub deduplicated: bool,
    }
}

rpc_type! {
    pub struct FileAttachResult {
        pub files: Vec<FileEntryResult>,
    }
}

rpc_type! {
    /// Parameters for `file/upload/begin`: announce one upload for a session.
    pub struct FileUploadBeginParams {
        pub session_id: String,
        /// Display name, at most 255 bytes; storage is content-addressed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub filename: Option<String>,
        /// Exact decoded size of the whole payload.
        pub size_bytes: u64,
        /// Optional hex SHA-256 of the whole payload, verified at commit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub sha256: Option<String>,
    }
}

rpc_type! {
    pub struct FileUploadBeginResult {
        /// Identifies the upload on this connection only.
        pub upload_id: String,
        /// Largest decoded chunk `file/upload/chunk` accepts.
        pub chunk_bytes: u64,
        /// Largest payload an upload may declare.
        pub max_bytes: u64,
    }
}

rpc_type! {
    /// Parameters for `file/upload/chunk`. Chunks arrive in order: `offset`
    /// must equal the bytes received so far. Resending an already-accepted
    /// chunk with identical bytes is acknowledged without change.
    pub struct FileUploadChunkParams {
        pub upload_id: String,
        pub offset: u64,
        pub data_b64: String,
    }
}

rpc_type! {
    pub struct FileUploadChunkResult {
        pub received_bytes: u64,
    }
}

rpc_type! {
    /// Parameters for `file/upload/commit`. The result is the same
    /// `FileEntryResult` that `file/attach` returns for one file.
    pub struct FileUploadCommitParams {
        pub upload_id: String,
    }
}

// ══════════════════════════════════════════════════════════════════════
// ── Session approval ─────────────────────────────────────────────────
// ══════════════════════════════════════════════════════════════════════

rpc_type! {
    pub struct SessionApproveParams {
        pub session_id: String,
        pub request_id: String,
        pub decision: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub replacement: Option<String>,
    }
}

rpc_type! {
    pub struct SessionApproveResult {
        pub session_id: String,
        pub request_id: String,
        pub acknowledged: bool,
        /// The bound request rejected this action and was still pending when
        /// the response was produced. Missing means retryability is unknown.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub retryable: Option<bool>,
    }
}

// ══════════════════════════════════════════════════════════════════════
// ── Logs ─────────────────────────────────────────────────────────────
// ══════════════════════════════════════════════════════════════════════

rpc_type! {
    /// Parameters shared by every `X/subscribe` method.
    #[derive(Default)]
    pub struct SubscribeParams {
        /// Resume after this sequence number: frames from `since_seq + 1`
        /// that are still buffered are replayed before live delivery. Omit
        /// for live frames only.
        #[serde(default)]
        pub since_seq: Option<u64>,
        /// The `epoch` the client's `since_seq` came from (returned by the
        /// subscribe result). Sequence numbers restart in every hub, so
        /// `since_seq` resumes only when this matches the current epoch;
        /// otherwise, or when omitted, every frame still buffered is replayed
        /// after a `subscription/lagged` with `epoch_changed: true`.
        #[serde(default)]
        pub epoch: Option<String>,
    }
}

rpc_type! {
    /// Every notification of the subscription carries `subscription_id` and
    /// its `seq`. `seq` here is the newest sequence number at subscribe time.
    pub struct LogsSubscribeResult {
        pub subscribed: bool,
        pub subscription_id: String,
        pub seq: u64,
        /// The hub's epoch: pass it back with `since_seq` to resume.
        pub epoch: String,
    }
}

rpc_type! {
    pub struct SubscriptionCancelParams {
        pub subscription_id: String,
    }
}

rpc_type! {
    pub struct SubscriptionCancelResult {
        /// `false` when no subscription with that id is open on this
        /// connection (already ended, or never existed).
        pub cancelled: bool,
    }
}

rpc_type! {
    /// `subscription/lagged`: frames `from_seq` up to (not including)
    /// `resume_seq` are gone; delivery continues at `resume_seq`.
    pub struct SubscriptionLagged {
        pub subscription_id: String,
        pub from_seq: u64,
        pub resume_seq: u64,
        /// The client's `since_seq` came from another epoch (the daemon
        /// restarted or reloaded). Nothing it saw can be matched here: this
        /// epoch's frames from `resume_seq` on are replayed, and those before
        /// it are gone.
        #[serde(default)]
        pub epoch_changed: bool,
    }
}

rpc_type! {
    pub struct LogsQueryParams {
        #[serde(default)]
        pub since_ts: Option<String>,
        #[serde(default)]
        pub until_ts: Option<String>,
        #[serde(default)]
        pub until_id: Option<String>,
        /// Byte offset to resume reading from. Set from the previous
        /// `LogsQueryResult::next_cursor_line_offset` for deterministic
        /// pagination regardless of id ordering.
        #[serde(default)]
        pub until_line_offset: Option<u64>,
        /// Segment-aware cursor. Set from `LogsQueryResult::next_segment_cursor`
        /// to paginate across rotated archive files. Takes precedence over
        /// `until_line_offset` when both are supplied.
        #[serde(default)]
        pub until_segment_cursor: Option<String>,
        #[serde(default)]
        pub severity_min: Option<u8>,
        #[serde(default)]
        pub q: Option<String>,
        #[serde(default)]
        pub category: Option<String>,
        #[serde(default)]
        pub action: Option<String>,
        #[serde(default)]
        pub outcome: Option<String>,
        #[serde(default)]
        pub trace_id: Option<String>,
        /// Exact SOP run correlation. Uses the canonical persisted-log
        /// attribution filter, including its compatibility bridge for older rows.
        #[serde(default)]
        pub sop_run_id: Option<String>,
        #[serde(default)]
        pub hide_internal: bool,
        #[serde(default)]
        pub limit: Option<usize>,
    }
}

rpc_type! {
    pub struct LogsQueryResult {
        pub events: Vec<serde_json::Value>,
        /// Resolved path of the active installed persistence writer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub log_path: Option<String>,
        /// Legacy cursor. Deprecated since 0.8.0; tracked for removal in
        /// <https://github.com/zeroclaw-labs/zeroclaw/issues/8012>.
        #[deprecated(
            since = "0.8.0",
            note = "tie-breaks by lexicographic id and can silently drop events; \
                    use `next_cursor_line_offset` / `until_line_offset` instead. \
                    Removal tracked in zeroclaw-labs/zeroclaw#8012."
        )]
        pub next_cursor: Option<(String, String)>,
        /// Byte offset past the last event on this page. Callers should
        /// pass this back as `until_line_offset` on the next request to
        /// resume without re-scanning already-read bytes.
        ///
        /// For multi-segment deployments, this is `None` when the oldest event
        /// on the page is in an archive file — use `next_segment_cursor` instead.
        pub next_cursor_line_offset: Option<u64>,
        /// Segment-aware cursor for the oldest event on this page. Pass back
        /// as `until_segment_cursor` to walk older pages across segment
        /// boundaries. Supersedes `next_cursor_line_offset` for `rotating`-mode
        /// deployments with multiple retained segments.
        pub next_segment_cursor: Option<String>,
        pub at_end: bool,
        /// True when a retained segment could not be read and was left out of
        /// this page. `at_end` then means "no older events among the segments
        /// that could be read", which is weaker than "no older events exist",
        /// so a client that stops paging on `at_end` should say the history is
        /// partial rather than present it as complete.
        pub incomplete: bool,
    }
}

rpc_type! {
    /// `logs/get` params — fetch a single event by id.
    pub struct LogsGetParams {
        pub id: String,
    }
}

rpc_type! {
    /// `logs/get` result. `event` is the full `LogEvent` payload
    /// (attributes, attribution map, span ids, …) that the Logs pane
    /// only renders inside the detail modal — list rows store
    /// preview-only data.
    pub struct LogsGetResult {
        pub event: serde_json::Value,
    }
}

rpc_type! {
    /// `events/history`: recent observer frames, oldest first.
    pub struct EventsHistoryResult {
        pub events: Vec<serde_json::Value>,
    }
}

// ══════════════════════════════════════════════════════════════════════
// ── Session update notifications ─────────────────────────────────────
// ══════════════════════════════════════════════════════════════════════

/// ACP plan-store operation whose durable projection failed.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PlanPersistenceOperation {
    Load,
    Write,
}

/// Stable status reported when ACP plan persistence is unavailable.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PlanPersistenceStatus {
    Unavailable,
}

/// Active ACP plan-persistence failure state projected on `session/state`.
/// Omitted when durable plan storage is healthy or no failure is active for
/// the live session.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub struct PlanPersistenceState {
    pub operation: PlanPersistenceOperation,
    pub status: PlanPersistenceStatus,
}

/// Typed session update events pushed via `session/update` notifications.
/// Replaces the hand-built `notification_for_turn_event` function.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionUpdateEvent {
    AgentMessageChunk {
        session_id: String,
        text: String,
    },
    AgentThoughtChunk {
        session_id: String,
        text: String,
    },
    ToolCall {
        session_id: String,
        tool_call_id: String,
        name: String,
        raw_input: Value,
    },
    ToolResult {
        session_id: String,
        tool_call_id: String,
        name: String,
        raw_output: String,
    },
    ApprovalRequest {
        session_id: String,
        request_id: String,
        tool_name: String,
        arguments_summary: String,
        timeout_secs: u64,
        /// Whether the viewer may offer persistent approval. Absent on older
        /// servers, which used the ordinary approval affordance.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allow_always: Option<bool>,
    },
    /// Per-LLM-call token usage. `input_tokens` is the cumulative context size
    /// for this turn. `max_context_tokens` is the preemptive-trim budget (the
    /// resolved `effective_context_budget`), preserving its original meaning as
    /// the value the meter fills toward. `model_context_window` is the model's
    /// full context window (provider `context_window`), exposed distinctly so a
    /// client can render capacity and budget separately. Any may be absent when
    /// the provider doesn't report usage or the value can't be resolved.
    ///
    /// `input_tokens_source` states where `input_tokens` came from. It is
    /// `provider` for a provider-reported count and `estimate` when the
    /// provider omitted usage and the runtime substituted a local estimate so
    /// the meter still has a numerator. Clients should render an estimated
    /// value as approximate. It is absent when `input_tokens` is absent.
    ContextUsage {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_tokens_source: Option<zeroclaw_api::agent::TokenCountSource>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_context_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_context_window: Option<u64>,
    },
    /// Emitted when the TodoWrite tool produces a plan. The `entries` array
    /// carries the normalized `PlanEntry` values (content, status, priority,
    /// optional activeForm) so the client can render the live tracker.
    Plan {
        session_id: String,
        entries: Vec<zeroclaw_api::plan::PlanEntry>,
    },
    /// A foreground delegate's tool call starting or finishing, attributed
    /// to the parent's `delegate` call. Live only: not in session history.
    DelegateActivity {
        session_id: String,
        #[serde(flatten)]
        activity: zeroclaw_api::agent::DelegateActivity,
    },
    /// Emitted when the TodoWrite plan remains live in memory, but the ACP
    /// durable store could not load or save the persisted projection. The
    /// details stay in logs; the client gets a stable status it can present
    /// without parsing storage errors.
    PlanPersistence {
        session_id: String,
        operation: PlanPersistenceOperation,
        status: PlanPersistenceStatus,
    },
    /// Terminal event for a turn. Replaces the response of `session/prompt`.
    /// `outcome` distinguishes a clean finish from a user-initiated cancel.
    TurnComplete {
        session_id: String,
        outcome: TurnCompletionOutcome,
        /// Final assistant text (Completed) or partial accumulated text
        /// at cancel point (Cancelled).
        content: String,
        /// Optional client-local turn identity, echoed from `session/prompt`.
        /// Absent for legacy callers that do not send one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_turn_generation: Option<u64>,
        /// Authoritative projected conversation-entry count after this turn.
        /// Absent for legacy or missing-session terminal events.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_count: Option<usize>,
        /// Structured safeguard-fallback attribution for a completed turn.
        /// `content` keeps its rendered footer for clients that predate this
        /// field. Only model names cross the wire, never the classifier
        /// category.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        safeguard_fallback: Option<SafeguardFallbackWire>,
        /// Token, cost, and context totals for the turn. Absent when the
        /// turn never reached a model call (refusals, missing sessions).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Box<TurnUsageTotals>>,
    },
    /// Recorded spend reached `cost.warn_at_percent` of a shared daily or
    /// monthly limit. Non-blocking and at most once per turn; the turn
    /// continues. `period` is `"day"` or `"month"`.
    BudgetWarning {
        session_id: String,
        current_usd: f64,
        limit_usd: f64,
        period: zeroclaw_api::agent::BudgetWarningPeriod,
    },
    /// Emitted whenever older whole turns were dropped from structured history
    /// to fit a token budget or message cap. Surfaces a user-visible "context
    /// was cut here" marker so trimming is never silent. `dropped_messages` is
    /// the count of conversation messages removed; `dropped_turns` and
    /// `kept_turns` describe the user-facing whole-turn accounting.
    HistoryTrimmed {
        session_id: String,
        dropped_messages: usize,
        dropped_turns: usize,
        kept_turns: usize,
        reason: String,
        /// Configured context token budget in effect at trim time. `None` for
        /// message-limit trims, which carry no token accounting.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token_budget: Option<u64>,
        /// Token count before trimming.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before: Option<u64>,
        /// Token count after trimming.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_after: Option<u64>,
        /// Provenance of `tokens_before` ("provider", "estimate", "calibrated").
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before_source: Option<zeroclaw_api::agent::TokenCountSource>,
        /// Provenance of `tokens_after` ("provider", "estimate", "calibrated").
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_after_source: Option<zeroclaw_api::agent::TokenCountSource>,
        /// The retained provider-facing request cannot be brought under the
        /// configured budget (protected newest turn plus schemas). History MAY
        /// have been trimmed on the way to that floor, so this flag — not
        /// `dropped_messages == 0` — is the authoritative "unsatisfiable"
        /// signal. Absent for ordinary trims.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unsatisfiable_floor: Option<bool>,
    },
}

/// Wire-stable subset of the runtime's `rpc::turn::TurnOutcome` for
/// `TurnComplete`. `messages` is intentionally not on the wire — the TUI
/// rebuilds from streamed chunks.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum TurnCompletionOutcome {
    Completed,
    Cancelled,
    Failed,
}

/// Which leg served a safeguard (refusal-triggered) fallback.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SafeguardFallbackKindWire {
    Server,
    Client,
    ClientServer,
}

rpc_type! {
    /// Display-only safeguard-fallback notice on `TurnComplete`.
    #[derive(PartialEq, Eq)]
    pub struct SafeguardFallbackWire {
        pub fallback_kind: SafeguardFallbackKindWire,
        pub requested_model: String,
        pub served_model: String,
    }
}

rpc_type! {
    /// Per-(provider, model) usage for one turn. Counts every billable
    /// attempt, including rejected fallback attempts.
    #[derive(Default, PartialEq)]
    pub struct ProviderUsageTotals {
        pub provider_ref: String,
        pub model: String,
        pub input_tokens: u64,
        pub output_tokens: u64,
        pub cached_input_tokens: u64,
        pub cost_usd: f64,
    }
}

rpc_type! {
    /// Turn-wide usage totals on `TurnComplete`, the RPC counterpart of the
    /// gateway chat socket's `done` frame. Totals and `usage_by_provider`
    /// include every billable attempt; the `last_*` fields and context
    /// limits describe the accepted call that served the turn.
    #[derive(Default, PartialEq)]
    pub struct TurnUsageTotals {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub input_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub output_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tokens_used: Option<u64>,
        /// Sum of `usage_by_provider[*].cost_usd`; absent when the sum is
        /// not positive (an unpriced turn).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cost_usd: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub provider_ref: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub last_input_tokens: Option<u64>,
        /// Proactive-trim budget of the serving route.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub max_context_tokens: Option<u64>,
        /// Configured context window of the serving model.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub model_context_window: Option<u64>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub usage_by_provider: Vec<ProviderUsageTotals>,
    }
}

// ══════════════════════════════════════════════════════════════════════
// ── Session overrides ────────────────────────────────────────────────
// ══════════════════════════════════════════════════════════════════════

/// Per-session model and sampling overrides carried by `session/configure`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct SessionOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
}

// ══════════════════════════════════════════════════════════════════════
// ── Plugin webhooks ──────────────────────────────────────────────────
// ══════════════════════════════════════════════════════════════════════

rpc_type! {
    /// One request header forwarded to the plugin. The core lowercases the
    /// name; the value may hold only visible ASCII, space and tab.
    pub struct PluginWebhookHeader {
        pub name: String,
        pub value: String,
    }
}

rpc_type! {
    /// `plugin-webhook/dispatch` params: one inbound webhook request for the
    /// channel plugin that owns `path`. Every field is required.
    pub struct PluginWebhookDispatchParams {
        /// Caller-chosen id naming this dispatch for `plugin-webhook/cancel`:
        /// 1 to 128 bytes of printable ASCII without spaces, unique among the
        /// connection's in-flight dispatches.
        pub request_id: String,
        /// Route path (the `{path}` of `/plugin/{path}`). An unknown or
        /// malformed path is the `not_found` outcome.
        pub path: String,
        /// `GET` or `POST`.
        pub method: String,
        /// Raw query string without the leading `?`.
        pub query: String,
        /// Request headers in order; repeated names are kept.
        pub headers: Vec<PluginWebhookHeader>,
        /// Exact body bytes, standard base64 with padding.
        pub body_b64: String,
    }
}

rpc_type! {
    /// How the core ingress answered one dispatch.
    #[derive(Copy, PartialEq, Eq)]
    pub enum PluginWebhookDispatchOutcome {
        /// The plugin accepted the request; no response body.
        Ack,
        /// The plugin answered with `body`.
        Reply,
        /// No live route owns the path, or the path is malformed.
        NotFound,
        /// The route queue or this connection's in-flight limit is full.
        QueueFull,
        /// The route or plugin could not take the request, or the daemon runs
        /// no plugin webhook ingress.
        Unavailable,
        /// The plugin rejected the request's credentials.
        Unauthorized,
        /// The plugin rejected the payload as malformed.
        BadRequest,
        /// The plugin's response broke the host response rules.
        InvalidResponse,
        /// No outcome within the deadline, counted from enqueue.
        Timeout,
        /// Cancelled by `plugin-webhook/cancel`. When the connection closes or
        /// the daemon reloads, in-flight dispatches end with no response.
        Cancelled,
    }
}

rpc_type! {
    /// `plugin-webhook/dispatch` result.
    #[derive(PartialEq, Eq)]
    pub struct PluginWebhookDispatchResult {
        pub outcome: PluginWebhookDispatchOutcome,
        /// Present only when `outcome` is `reply`; at most 4096 UTF-8 bytes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub body: Option<String>,
    }
}

rpc_type! {
    /// `plugin-webhook/cancel` params.
    pub struct PluginWebhookCancelParams {
        /// The `request_id` of a dispatch in flight on this connection.
        pub request_id: String,
    }
}

rpc_type! {
    /// `plugin-webhook/cancel` result.
    pub struct PluginWebhookCancelResult {
        /// `true` when a dispatch with that id was in flight on this
        /// connection. The dispatch's own response stays authoritative for
        /// its outcome.
        pub cancelled: bool,
    }
}

rpc_type! {
    /// One published plugin webhook route and the channel instance that owns it.
    pub struct PluginWebhookRouteInfo {
        pub path: String,
        /// Plugin package name.
        pub plugin: String,
        /// Configured channel alias of the owning instance.
        pub channel_alias: String,
    }
}

rpc_type! {
    /// `plugin-webhook/routes` result: a diagnostic snapshot of the routes.
    pub struct PluginWebhookRoutesResult {
        /// Route generation of this daemon generation's registry. It
        /// increments each time the channel supervisor starts a generation and
        /// restarts after a reload, so compare it only within one connection.
        pub generation: u64,
        /// Sorted by `path`.
        pub routes: Vec<PluginWebhookRouteInfo>,
    }
}

/// Longest plugin webhook `request_id`, in bytes.
pub const MAX_PLUGIN_WEBHOOK_REQUEST_ID_BYTES: usize = 128;

/// Whether `id` is a well-formed plugin webhook `request_id`: 1 to
/// [`MAX_PLUGIN_WEBHOOK_REQUEST_ID_BYTES`] bytes of printable ASCII without
/// spaces.
#[must_use]
pub fn is_valid_plugin_webhook_request_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_PLUGIN_WEBHOOK_REQUEST_ID_BYTES
        && id.bytes().all(|byte| byte.is_ascii_graphic())
}

impl From<zeroclaw_api::webhook::PluginWebhookOutcome> for PluginWebhookDispatchResult {
    fn from(outcome: zeroclaw_api::webhook::PluginWebhookOutcome) -> Self {
        use PluginWebhookDispatchOutcome as Wire;
        use zeroclaw_api::webhook::PluginWebhookOutcome as Ingress;
        // No wildcard: a new ingress outcome must choose its wire name here.
        let outcome = match outcome {
            Ingress::Reply(body) => {
                return Self {
                    outcome: Wire::Reply,
                    body: Some(body),
                };
            }
            Ingress::Ack => Wire::Ack,
            Ingress::NotFound => Wire::NotFound,
            Ingress::QueueFull => Wire::QueueFull,
            Ingress::Unavailable => Wire::Unavailable,
            Ingress::Unauthorized => Wire::Unauthorized,
            Ingress::BadRequest => Wire::BadRequest,
            Ingress::InvalidResponse => Wire::InvalidResponse,
            Ingress::Timeout => Wire::Timeout,
            Ingress::Cancelled => Wire::Cancelled,
        };
        Self {
            outcome,
            body: None,
        }
    }
}

/// Why a `plugin-webhook/dispatch` result cannot be read as an outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidDispatchResult {
    /// `reply` arrived without its `body`.
    ReplyWithoutBody,
    /// A `body` arrived with an outcome other than `reply`.
    BodyWithoutReply,
}

impl InvalidDispatchResult {
    /// Stable log key.
    #[must_use]
    pub fn reason(self) -> &'static str {
        match self {
            Self::ReplyWithoutBody => "reply_without_body",
            Self::BodyWithoutReply => "body_without_reply",
        }
    }
}

impl PluginWebhookDispatchResult {
    /// Read the result a core sent back. A reply body over
    /// [`zeroclaw_api::webhook::MAX_WEBHOOK_RESPONSE_BODY_BYTES`] is the
    /// `InvalidResponse` outcome, as it is in process, so a caller never
    /// forwards a reply the ingress would have refused.
    pub fn into_outcome(
        self,
    ) -> Result<zeroclaw_api::webhook::PluginWebhookOutcome, InvalidDispatchResult> {
        use PluginWebhookDispatchOutcome as Wire;
        use zeroclaw_api::webhook::{
            MAX_WEBHOOK_RESPONSE_BODY_BYTES, PluginWebhookOutcome as Ingress,
        };
        let outcome = match (self.outcome, self.body) {
            (Wire::Reply, Some(body)) if body.len() <= MAX_WEBHOOK_RESPONSE_BODY_BYTES => {
                Ingress::Reply(body)
            }
            (Wire::Reply, Some(_)) => Ingress::InvalidResponse,
            (Wire::Reply, None) => return Err(InvalidDispatchResult::ReplyWithoutBody),
            (_, Some(_)) => return Err(InvalidDispatchResult::BodyWithoutReply),
            (Wire::Ack, None) => Ingress::Ack,
            (Wire::NotFound, None) => Ingress::NotFound,
            (Wire::QueueFull, None) => Ingress::QueueFull,
            (Wire::Unavailable, None) => Ingress::Unavailable,
            (Wire::Unauthorized, None) => Ingress::Unauthorized,
            (Wire::BadRequest, None) => Ingress::BadRequest,
            (Wire::InvalidResponse, None) => Ingress::InvalidResponse,
            (Wire::Timeout, None) => Ingress::Timeout,
            (Wire::Cancelled, None) => Ingress::Cancelled,
        };
        Ok(outcome)
    }
}

// ══════════════════════════════════════════════════════════════════════
// ── Quickstart (wire-stable subset) ──────────────────────────────────
// ══════════════════════════════════════════════════════════════════════

rpc_type! {
    /// Mirrors `zeroclaw_gateway::api_quickstart::QuickstartState`.
    pub struct QuickstartStateResult {
        pub quickstart_completed: bool,
        pub agents: Vec<String>,
        pub risk_profiles: Vec<String>,
        pub runtime_profiles: Vec<String>,
        /// Canonical runtime fallback for providers without a recommendation.
        #[serde(default)]
        pub default_runtime_profile: Option<String>,
        /// `<provider_type>.<alias>` refs.
        pub model_providers: Vec<String>,
        /// `<channel_type>.<alias>` refs.
        pub channels: Vec<String>,
        /// Subset of `channels` not yet bound to any agent — safe to
        /// reuse without breaking the one-channel-one-agent invariant.
        #[serde(default)]
        pub unassigned_channels: Vec<String>,
        /// `<storage_type>.<alias>` refs.
        pub storage: Vec<String>,
        /// Picker rows for "Create new model provider" — sourced from
        /// the canonical `zeroclaw_providers::list_model_providers()`
        /// registry by the runtime's `quickstart::snapshot_state`.
        pub model_provider_types: Vec<QuickstartTypeOption>,
        /// Picker rows for "Create new channel" — sourced from the
        /// schema's `ChannelsConfig` by walking its serialised
        /// top-level keys, so adding a channel family in the schema
        /// surfaces here automatically.
        pub channel_types: Vec<QuickstartTypeOption>,
    }
}

rpc_type! {
    /// One row in the Quickstart "Create new …" picker. The TUI and
    /// web surfaces both render this list as-is — no hardcoded
    /// option lists on either side.
    pub struct QuickstartTypeOption {
        /// Canonical kebab-case identifier written into config
        /// (`anthropic`, `telegram`, `wecom-ws`, …).
        pub kind: String,
        /// Human-readable picker label.
        pub display_name: String,
        /// `true` when the entry runs locally and needs no remote
        /// credential. Always `false` for channels.
        pub local: bool,
        /// Daemon-derived runtime preset to auto-select for this provider.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub default_runtime_profile: Option<String>,
    }
}

rpc_type! {
    pub struct QuickstartValidateParams {
        pub submission: BuilderSubmission,
    }
}

rpc_type! {
    pub struct QuickstartApplyParams {
        pub submission: BuilderSubmission,
    }
}

rpc_type! {
    pub struct QuickstartDismissResult {
        pub recorded: bool,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn chat_mode_serializes_as_snake_case() {
        assert_eq!(serde_json::to_value(ChatMode::Chat).unwrap(), json!("chat"));
        assert_eq!(serde_json::to_value(ChatMode::Acp).unwrap(), json!("acp"));
    }

    #[test]
    fn chat_mode_deserializes_from_snake_case() {
        assert_eq!(
            serde_json::from_value::<ChatMode>(json!("chat")).unwrap(),
            ChatMode::Chat
        );
        assert_eq!(
            serde_json::from_value::<ChatMode>(json!("acp")).unwrap(),
            ChatMode::Acp
        );
    }

    #[test]
    fn status_result_shell_profile_round_trips_and_defaults_absent() {
        let legacy: StatusResult = serde_json::from_value(json!({
            "server_version": "0.8.4",
            "protocol_version": 1,
            "active_sessions": 0,
            "session_ids": []
        }))
        .unwrap();

        assert_eq!(legacy.shell_profile, None);
        let legacy_wire = serde_json::to_value(&legacy).unwrap();
        assert!(legacy_wire.get("shell_profile").is_none());

        let status = StatusResult {
            server_version: "0.8.4".into(),
            protocol_version: 1,
            active_sessions: 0,
            session_ids: vec![],
            config_dir: None,
            config_file: None,
            config_kind: None,
            local_ipc_endpoint: None,
            shell_profile: Some(RuntimeShellProfile {
                name: "pwsh".into(),
                family: RuntimeShellFamily::PowerShell,
            }),
        };

        let wire = serde_json::to_value(&status).unwrap();
        assert_eq!(
            wire["shell_profile"],
            json!({
                "name": "pwsh",
                "family": "powershell"
            })
        );

        let round_trip: StatusResult = serde_json::from_value(wire).unwrap();
        assert_eq!(round_trip.shell_profile, status.shell_profile);
    }

    #[test]
    fn session_prompt_turn_generation_is_optional_and_wire_stable() {
        let legacy: SessionPromptParams = serde_json::from_value(json!({
            "session_id": "s",
            "prompt": "hello",
        }))
        .unwrap();
        assert_eq!(legacy.client_turn_generation, None);
        assert!(
            serde_json::to_value(&legacy)
                .unwrap()
                .get("client_turn_generation")
                .is_none()
        );

        let current: SessionPromptParams = serde_json::from_value(json!({
            "session_id": "s",
            "prompt": "hello",
            "client_turn_generation": 9,
        }))
        .unwrap();
        assert_eq!(current.client_turn_generation, Some(9));
        assert_eq!(
            serde_json::to_value(&current).unwrap()["client_turn_generation"],
            json!(9)
        );
    }

    #[test]
    fn file_source_default_is_file() {
        // `FileSource` does not derive `PartialEq`; assert via the wire
        // spelling instead. Default is `File` per the `#[default]`
        // attribute — drift here would change file-attach defaults for
        // every caller.
        assert_eq!(
            serde_json::to_value(FileSource::default()).unwrap(),
            json!("file")
        );
        assert_eq!(
            serde_json::to_value(FileSource::File).unwrap(),
            json!("file")
        );
        assert_eq!(
            serde_json::to_value(FileSource::Clipboard).unwrap(),
            json!("clipboard")
        );
    }

    #[test]
    fn turn_completion_outcome_round_trips_each_variant() {
        for variant in [
            TurnCompletionOutcome::Completed,
            TurnCompletionOutcome::Cancelled,
            TurnCompletionOutcome::Failed,
        ] {
            let s = serde_json::to_value(variant).unwrap();
            let back: TurnCompletionOutcome = serde_json::from_value(s.clone()).unwrap();
            assert_eq!(back, variant, "round-trip failed for {s:?}");
        }
        // Lock the wire spelling — older clients string-match on these.
        assert_eq!(
            serde_json::to_value(TurnCompletionOutcome::Completed).unwrap(),
            json!("completed")
        );
    }

    #[test]
    fn approval_result_retry_status_is_optional_on_the_wire() {
        let old = serde_json::json!({"session_id":"s", "request_id":"r", "acknowledged":false});
        let parsed: SessionApproveResult = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(parsed.retryable, None);
        assert_eq!(serde_json::to_value(parsed).unwrap(), old);
        let retry = serde_json::json!({"session_id":"s", "request_id":"r", "acknowledged":false, "retryable":true});
        let parsed: SessionApproveResult = serde_json::from_value(retry.clone()).unwrap();
        assert_eq!(parsed.retryable, Some(true));
        assert_eq!(serde_json::to_value(parsed).unwrap(), retry);
    }

    #[test]
    fn session_id_params_keep_optional_deletion_domain_wire_compatibility() {
        let old: SessionDeleteParams =
            serde_json::from_value(json!({ "session_id": "s" })).unwrap();
        assert_eq!(old.chat_mode, None);
        assert!(
            serde_json::to_value(old)
                .unwrap()
                .get("chat_mode")
                .is_none()
        );
        let scoped: SessionDeleteParams =
            serde_json::from_value(json!({ "session_id": "s", "chat_mode": "acp" })).unwrap();
        assert_eq!(scoped.chat_mode, Some(ChatMode::Acp));
        assert_eq!(serde_json::to_value(scoped).unwrap()["chat_mode"], "acp");
        let unrelated: SessionIdParams =
            serde_json::from_value(json!({ "session_id": "s", "chat_mode": "future-mode" }))
                .unwrap();
        assert_eq!(unrelated.session_id, "s");
    }

    #[test]
    fn approval_request_preserves_optional_always_policy() {
        for (field, expected) in [
            (None, None),
            (Some(false), Some(false)),
            (Some(true), Some(true)),
        ] {
            let mut wire = json!({
                "type": "approval_request", "session_id": "s",
                "request_id": "r", "tool_name": "session_prompt_set",
                "arguments_summary": "a task", "timeout_secs": 30,
            });
            if let Some(value) = field {
                wire["allow_always"] = json!(value);
            }
            let event: SessionUpdateEvent = serde_json::from_value(wire).unwrap();
            let SessionUpdateEvent::ApprovalRequest { allow_always, .. } = &event else {
                panic!("expected approval request");
            };
            assert_eq!(*allow_always, expected);
            let encoded = serde_json::to_value(event).unwrap();
            assert_eq!(
                encoded.get("allow_always"),
                expected.map(serde_json::Value::Bool).as_ref()
            );
        }
    }

    #[test]
    fn session_update_event_uses_snake_case_variants() {
        // Variants stay PascalCase → wire is snake_case, including the
        // multi-word ones that historically drifted when serde flattened
        // them. The discriminant lives under `"type"` (adjacent tagging)
        // — a change here would break every TUI that subscribes.
        let evt = SessionUpdateEvent::AgentMessageChunk {
            session_id: "s".into(),
            text: "t".into(),
        };
        let v = serde_json::to_value(evt).unwrap();
        assert_eq!(v["type"], json!("agent_message_chunk"));
        assert_eq!(v["session_id"], json!("s"));
        assert_eq!(v["text"], json!("t"));

        let evt = SessionUpdateEvent::ApprovalRequest {
            session_id: "s".into(),
            request_id: "r".into(),
            tool_name: "shell".into(),
            arguments_summary: "ls".into(),
            timeout_secs: 30,
            allow_always: None,
        };
        let v = serde_json::to_value(evt).unwrap();
        assert_eq!(v["type"], json!("approval_request"));
        assert!(v.get("tool_name").is_some(), "got: {v}");

        let evt = SessionUpdateEvent::TurnComplete {
            session_id: "s".into(),
            outcome: TurnCompletionOutcome::Cancelled,
            content: "cancelled".into(),
            client_turn_generation: Some(9),
            message_count: Some(4),
            safeguard_fallback: None,
            usage: None,
        };
        let v = serde_json::to_value(evt).unwrap();
        assert_eq!(v["type"], json!("turn_complete"));
        assert_eq!(v["client_turn_generation"], json!(9));
        assert_eq!(v["message_count"], json!(4));
        assert!(
            v.get("safeguard_fallback").is_none() && v.get("usage").is_none(),
            "absent extras must not appear on the wire for older clients: {v}"
        );
    }

    #[test]
    fn turn_complete_carries_safeguard_and_usage_totals_additively() {
        let evt = SessionUpdateEvent::TurnComplete {
            session_id: "s".into(),
            outcome: TurnCompletionOutcome::Completed,
            content: "answer".into(),
            client_turn_generation: None,
            message_count: Some(2),
            safeguard_fallback: Some(SafeguardFallbackWire {
                fallback_kind: SafeguardFallbackKindWire::ClientServer,
                requested_model: "big".into(),
                served_model: "small".into(),
            }),
            usage: Some(Box::new(TurnUsageTotals {
                input_tokens: Some(10),
                output_tokens: Some(5),
                tokens_used: Some(15),
                cost_usd: Some(0.25),
                provider_ref: Some("openai.default".into()),
                model: Some("small".into()),
                last_input_tokens: Some(10),
                max_context_tokens: Some(8000),
                model_context_window: Some(128_000),
                usage_by_provider: vec![ProviderUsageTotals {
                    provider_ref: "openai.default".into(),
                    model: "small".into(),
                    input_tokens: 10,
                    output_tokens: 5,
                    cached_input_tokens: 0,
                    cost_usd: 0.25,
                }],
            })),
        };
        let v = serde_json::to_value(evt).unwrap();
        // Existing fields keep their meaning.
        assert_eq!(v["content"], json!("answer"));
        assert_eq!(v["outcome"], json!("completed"));
        assert_eq!(
            v["safeguard_fallback"],
            json!({"fallback_kind": "client_server", "requested_model": "big", "served_model": "small"})
        );
        assert_eq!(v["usage"]["cost_usd"], json!(0.25));
        assert_eq!(v["usage"]["tokens_used"], json!(15));
        assert_eq!(v["usage"]["max_context_tokens"], json!(8000));
        assert_eq!(v["usage"]["model_context_window"], json!(128_000));
        assert_eq!(
            v["usage"]["usage_by_provider"][0]["provider_ref"],
            json!("openai.default")
        );
        let round: SessionUpdateEvent = serde_json::from_value(v).unwrap();
        assert!(matches!(
            round,
            SessionUpdateEvent::TurnComplete {
                usage: Some(_),
                safeguard_fallback: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn initialize_params_defaults_protocol_version_to_one() {
        // Older clients omit `protocol_version`; the runtime must default
        // to `1` so the handshake succeeds without an explicit version.
        let p: InitializeParams = serde_json::from_value(json!({})).unwrap();
        assert_eq!(p.protocol_version, 1);
    }

    #[test]
    fn logs_query_params_accepts_sop_run_filter() {
        let params: LogsQueryParams = serde_json::from_value(json!({
            "sop_run_id": "run-123-0001",
            "limit": 25
        }))
        .unwrap();
        assert_eq!(params.sop_run_id.as_deref(), Some("run-123-0001"));
        assert_eq!(params.limit, Some(25));
    }

    #[test]
    fn config_section_group_key_is_additive_on_the_wire() {
        let legacy: ConfigSectionEntry = serde_json::from_value(json!({
            "key": "cron",
            "label": "Cron",
            "help": "Scheduled tasks",
            "has_picker": true,
            "completed": false,
            "group": "Agent"
        }))
        .unwrap();
        assert!(legacy.group_key.is_empty());

        let current = ConfigSectionEntry {
            key: "cron".into(),
            label: "Cron".into(),
            help: "Scheduled tasks".into(),
            has_picker: true,
            completed: false,
            ready: false,
            group: "Agent".into(),
            group_key: "agent".into(),
            is_quickstart: true,
            shape: None,
            cost_category: String::new(),
        };
        let value = serde_json::to_value(current).unwrap();
        assert_eq!(value["group"], json!("Agent"));
        assert_eq!(value["group_key"], json!("agent"));
    }

    #[test]
    fn initialize_params_accepts_snake_case_field_names() {
        let p: InitializeParams = serde_json::from_value(json!({
            "protocol_version": 2,
            "tui_id": "abc",
            "tui_sig": "sig",
            "env": {"PATH": "/bin"}
        }))
        .unwrap();
        assert_eq!(p.protocol_version, 2);
        assert_eq!(p.tui_id.as_deref(), Some("abc"));
        assert_eq!(p.env.get("PATH").map(String::as_str), Some("/bin"));
    }

    #[test]
    fn initialize_params_renames_client_capabilities_field() {
        // The ACP elicitation RFD uses camelCase on the wire; the rename
        // is a one-shot field-level override — losing it would silently
        // break elicitation handshake for every TUI that speaks it.
        let p: InitializeParams = serde_json::from_value(json!({
            "clientCapabilities": {"elicitation": {"form": true}}
        }))
        .unwrap();
        let caps = p.client_capabilities.expect("rename lost the field");
        assert_eq!(caps["elicitation"]["form"], json!(true));
    }

    #[test]
    fn file_entry_skips_none_optional_fields_in_output() {
        // `skip_serializing_if = "Option::is_none"` is what keeps the
        // wire format tight for older clients that don't understand the
        // `data_b64` field. Symmetric with the deserialize side.
        let entry = FileEntry {
            path: Some("/tmp/x".into()),
            data_b64: None,
            filename: None,
            mime_type: None,
            source: FileSource::File,
        };
        let v = serde_json::to_value(entry).unwrap();
        assert_eq!(v["path"], json!("/tmp/x"));
        assert_eq!(v["source"], json!("file"));
        assert!(
            v.as_object().unwrap().get("data_b64").is_none(),
            "None data_b64 leaked into wire: {v}"
        );
        assert!(
            v.as_object().unwrap().get("filename").is_none(),
            "None filename leaked into wire: {v}"
        );
    }

    #[test]
    fn file_entry_deserializes_when_only_path_is_present() {
        // The contract is "path OR data_b64"; the schema must accept
        // path-only entries without forcing the caller to send nulls.
        let entry: FileEntry = serde_json::from_value(json!({"path": "/tmp/a"})).unwrap();
        assert_eq!(entry.path.as_deref(), Some("/tmp/a"));
        assert!(entry.data_b64.is_none());
        assert_eq!(serde_json::to_value(entry.source).unwrap(), json!("file"));
    }

    #[test]
    fn tui_list_entry_round_trip_preserves_all_fields() {
        let entry = TuiListEntry {
            tui_id: "tui-1".into(),
            connected_at: "2026-06-29T10:00:00Z".into(),
            connected_at_unix: 1_750_000_000,
            peer_label: "desktop".into(),
            transport: "wss".into(),
        };
        let v: Value = serde_json::to_value(&entry).unwrap();
        let back: TuiListEntry = serde_json::from_value(v).unwrap();
        assert_eq!(back.tui_id, entry.tui_id);
        assert_eq!(back.connected_at_unix, entry.connected_at_unix);
        assert_eq!(back.transport, entry.transport);
    }

    #[test]
    fn quickstart_type_option_round_trip() {
        let opt = QuickstartTypeOption {
            kind: "anthropic".into(),
            display_name: "Anthropic".into(),
            local: false,
            default_runtime_profile: Some("unbounded".into()),
        };
        let v = serde_json::to_value(&opt).unwrap();
        assert_eq!(v["kind"], json!("anthropic"));
        assert_eq!(v["local"], json!(false));
        assert_eq!(v["default_runtime_profile"], json!("unbounded"));
        let back: QuickstartTypeOption = serde_json::from_value(v).unwrap();
        assert_eq!(back.kind, opt.kind);
        assert_eq!(back.local, opt.local);
        assert_eq!(back.default_runtime_profile, opt.default_runtime_profile);
    }

    #[test]
    #[expect(
        deprecated,
        reason = "the fixture sets the deprecated next_cursor field"
    )]
    fn logs_query_result_exposes_active_log_path_when_present() {
        let result = LogsQueryResult {
            events: Vec::new(),
            log_path: Some("/var/lib/zeroclaw/runtime-trace.jsonl".into()),
            next_cursor: None,
            next_cursor_line_offset: None,
            next_segment_cursor: None,
            at_end: true,
            incomplete: false,
        };

        let value = serde_json::to_value(result).expect("logs/query result");
        assert_eq!(
            value["log_path"],
            json!("/var/lib/zeroclaw/runtime-trace.jsonl")
        );
    }

    #[test]
    fn plugin_webhook_dispatch_outcome_wire_names() {
        for (outcome, wire) in [
            (PluginWebhookDispatchOutcome::Ack, "ack"),
            (PluginWebhookDispatchOutcome::Reply, "reply"),
            (PluginWebhookDispatchOutcome::NotFound, "not_found"),
            (PluginWebhookDispatchOutcome::QueueFull, "queue_full"),
            (PluginWebhookDispatchOutcome::Unavailable, "unavailable"),
            (PluginWebhookDispatchOutcome::Unauthorized, "unauthorized"),
            (PluginWebhookDispatchOutcome::BadRequest, "bad_request"),
            (
                PluginWebhookDispatchOutcome::InvalidResponse,
                "invalid_response",
            ),
            (PluginWebhookDispatchOutcome::Timeout, "timeout"),
            (PluginWebhookDispatchOutcome::Cancelled, "cancelled"),
        ] {
            assert_eq!(serde_json::to_value(outcome).unwrap(), json!(wire));
            assert_eq!(
                serde_json::from_value::<PluginWebhookDispatchOutcome>(json!(wire)).unwrap(),
                outcome
            );
        }
    }

    #[test]
    fn plugin_webhook_dispatch_result_from_outcome() {
        use zeroclaw_api::webhook::PluginWebhookOutcome as Ingress;
        for (outcome, wire) in [
            (Ingress::Ack, json!({"outcome": "ack"})),
            (
                Ingress::Reply("hi".into()),
                json!({"outcome": "reply", "body": "hi"}),
            ),
            (
                Ingress::Reply(String::new()),
                json!({"outcome": "reply", "body": ""}),
            ),
            (Ingress::NotFound, json!({"outcome": "not_found"})),
            (Ingress::QueueFull, json!({"outcome": "queue_full"})),
            (Ingress::Unavailable, json!({"outcome": "unavailable"})),
            (Ingress::Unauthorized, json!({"outcome": "unauthorized"})),
            (Ingress::BadRequest, json!({"outcome": "bad_request"})),
            (
                Ingress::InvalidResponse,
                json!({"outcome": "invalid_response"}),
            ),
            (Ingress::Timeout, json!({"outcome": "timeout"})),
            (Ingress::Cancelled, json!({"outcome": "cancelled"})),
        ] {
            let shown = format!("{outcome:?}");
            let result = PluginWebhookDispatchResult::from(outcome);
            assert_eq!(serde_json::to_value(&result).unwrap(), wire, "{shown}");
            let parsed: PluginWebhookDispatchResult = serde_json::from_value(wire).unwrap();
            assert_eq!(parsed, result, "{shown}");
        }
        assert_eq!(
            zeroclaw_api::webhook::MAX_WEBHOOK_RESPONSE_BODY_BYTES,
            4096,
            "the `body` doc and rpc-socket.md state this bound"
        );
    }

    #[test]
    fn plugin_webhook_dispatch_result_round_trips_every_outcome() {
        use zeroclaw_api::webhook::{MAX_WEBHOOK_RESPONSE_BODY_BYTES, PluginWebhookOutcome};
        for outcome in [
            PluginWebhookOutcome::Ack,
            PluginWebhookOutcome::Reply("challenge".into()),
            PluginWebhookOutcome::Reply(String::new()),
            PluginWebhookOutcome::Reply("x".repeat(MAX_WEBHOOK_RESPONSE_BODY_BYTES)),
            PluginWebhookOutcome::NotFound,
            PluginWebhookOutcome::QueueFull,
            PluginWebhookOutcome::Unavailable,
            PluginWebhookOutcome::Unauthorized,
            PluginWebhookOutcome::BadRequest,
            PluginWebhookOutcome::InvalidResponse,
            PluginWebhookOutcome::Timeout,
            PluginWebhookOutcome::Cancelled,
        ] {
            let result = PluginWebhookDispatchResult::from(outcome.clone());
            assert_eq!(result.clone().into_outcome(), Ok(outcome.clone()));
            let wire = serde_json::to_value(&result).unwrap();
            let parsed: PluginWebhookDispatchResult = serde_json::from_value(wire).unwrap();
            assert_eq!(parsed.into_outcome(), Ok(outcome));
        }
    }

    #[test]
    fn plugin_webhook_dispatch_result_rejects_inconsistent_bodies() {
        use zeroclaw_api::webhook::{MAX_WEBHOOK_RESPONSE_BODY_BYTES, PluginWebhookOutcome};
        let result = |wire: Value| serde_json::from_value::<PluginWebhookDispatchResult>(wire);

        assert_eq!(
            result(json!({"outcome": "reply"})).unwrap().into_outcome(),
            Err(InvalidDispatchResult::ReplyWithoutBody)
        );
        for outcome in ["ack", "not_found", "unavailable", "timeout", "cancelled"] {
            assert_eq!(
                result(json!({"outcome": outcome, "body": "x"}))
                    .unwrap()
                    .into_outcome(),
                Err(InvalidDispatchResult::BodyWithoutReply),
                "{outcome}"
            );
        }
        let oversized = "x".repeat(MAX_WEBHOOK_RESPONSE_BODY_BYTES + 1);
        assert_eq!(
            result(json!({"outcome": "reply", "body": oversized}))
                .unwrap()
                .into_outcome(),
            Ok(PluginWebhookOutcome::InvalidResponse)
        );
        assert!(result(json!({"outcome": "bogus"})).is_err());
        assert_eq!(
            InvalidDispatchResult::ReplyWithoutBody.reason(),
            "reply_without_body"
        );
        assert_eq!(
            InvalidDispatchResult::BodyWithoutReply.reason(),
            "body_without_reply"
        );
    }

    #[test]
    fn plugin_webhook_dispatch_params_require_every_field() {
        let complete = json!({
            "request_id": "gw-1",
            "path": "fixture",
            "method": "POST",
            "query": "a=1",
            "headers": [{"name": "x-signature", "value": "v"}],
            "body_b64": "e30=",
        });
        let parsed: PluginWebhookDispatchParams = serde_json::from_value(complete.clone()).unwrap();
        assert_eq!(parsed.request_id, "gw-1");
        assert_eq!(parsed.headers.len(), 1);
        assert_eq!(parsed.headers[0].name, "x-signature");
        assert_eq!(parsed.body_b64, "e30=");

        for missing in [
            "request_id",
            "path",
            "method",
            "query",
            "headers",
            "body_b64",
        ] {
            let mut params = complete.clone();
            params.as_object_mut().unwrap().remove(missing);
            assert!(
                serde_json::from_value::<PluginWebhookDispatchParams>(params).is_err(),
                "a dispatch without `{missing}` must not parse"
            );
        }
    }

    #[test]
    fn plugin_webhook_request_id_rule() {
        let longest = "x".repeat(MAX_PLUGIN_WEBHOOK_REQUEST_ID_BYTES);
        for valid in ["a", longest.as_str(), "gw-1:2/3"] {
            assert!(is_valid_plugin_webhook_request_id(valid), "{valid:?}");
        }
        let too_long = "x".repeat(MAX_PLUGIN_WEBHOOK_REQUEST_ID_BYTES + 1);
        for invalid in ["", too_long.as_str(), "a b", "a\tb", "a\n", "\u{e9}"] {
            assert!(!is_valid_plugin_webhook_request_id(invalid), "{invalid:?}");
        }
    }

    #[test]
    fn session_messages_params_omit_absent_cursor() {
        let params = SessionMessagesParams {
            session_id: "session".into(),
            limit: None,
            before_index: None,
            cursor: None,
        };
        let wire = serde_json::to_value(params).unwrap();
        assert!(wire.get("cursor").is_none());
    }

    #[test]
    fn oidc_refresh_payload_is_closed_and_redacted() {
        let params: OidcDeviceAuthParams =
            serde_json::from_value(json!({ "auth_provider": "oidc.corp" })).unwrap();
        assert_eq!(params.auth_provider, "oidc.corp");

        let extra_device_id = serde_json::from_value::<OidcDeviceAuthParams>(json!({
            "auth_provider": "oidc.corp",
            "device_id": "device-spoof"
        }));
        assert!(
            extra_device_id.is_err(),
            "unexpected device_id field must be rejected"
        );

        let extra_credentials = serde_json::from_value::<OidcDeviceAuthParams>(json!({
            "auth_provider": "oidc.corp",
            "credentials": "client-secret"
        }));
        assert!(
            extra_credentials.is_err(),
            "unexpected credentials field must be rejected"
        );

        let token = "synthetic-oidc-access-token-do-not-log";
        let with_expiry = OidcRefreshResult {
            access_token: token.into(),
            expires_in: Some(3600),
        };
        let debug_repr = format!("{with_expiry:?}");
        assert!(
            !debug_repr.contains(token),
            "access_token leaked into Debug output: {debug_repr}"
        );

        let wire_with_expiry = serde_json::to_value(&with_expiry).unwrap();
        assert_eq!(
            wire_with_expiry,
            json!({
                "access_token": token,
                "expires_in": 3600
            })
        );

        let without_expiry = OidcRefreshResult {
            access_token: token.into(),
            expires_in: None,
        };
        let wire_without_expiry = serde_json::to_value(&without_expiry).unwrap();
        assert_eq!(
            wire_without_expiry,
            json!({
                "access_token": token
            })
        );
        assert!(
            wire_without_expiry.get("expires_in").is_none(),
            "expires_in must be omitted when None: {wire_without_expiry}"
        );

        let sign_out = OidcSignOutResult {};
        assert_eq!(serde_json::to_value(&sign_out).unwrap(), json!({}));
    }

    #[test]
    fn session_state_plan_persistence_is_optional_and_stable() {
        let healthy = SessionStateResult {
            session_id: "sess-1".into(),
            state: "idle".into(),
            turn_id: None,
            turn_started_at: None,
            plan: None,
            plan_persistence: None,
        };
        let wire_healthy = serde_json::to_value(&healthy).unwrap();
        assert!(
            wire_healthy.get("plan_persistence").is_none(),
            "healthy session/state must omit plan_persistence: {wire_healthy}"
        );

        let legacy: SessionStateResult = serde_json::from_value(json!({
            "session_id": "sess-1",
            "state": "idle"
        }))
        .unwrap();
        assert_eq!(legacy.plan_persistence, None);

        let failed = SessionStateResult {
            session_id: "sess-1".into(),
            state: "running".into(),
            turn_id: Some("1".into()),
            turn_started_at: None,
            plan: None,
            plan_persistence: Some(PlanPersistenceState {
                operation: PlanPersistenceOperation::Write,
                status: PlanPersistenceStatus::Unavailable,
            }),
        };
        let wire_failed = serde_json::to_value(&failed).unwrap();
        assert_eq!(
            wire_failed["plan_persistence"],
            json!({
                "operation": "write",
                "status": "unavailable"
            })
        );
        let round: SessionStateResult = serde_json::from_value(wire_failed).unwrap();
        assert_eq!(round.plan_persistence, failed.plan_persistence);
    }
}
