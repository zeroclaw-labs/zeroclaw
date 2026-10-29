//! Shared request/response types for the ZeroClaw RPC + gateway API surface.
//!
//! The wire-stable types live in `zeroclaw_rpc_proto::types` and are
//! re-exported here, so `use zeroclaw_runtime::rpc::types::*` resolves every
//! name a dispatcher or client needs. The types defined below are the ones
//! whose fields are runtime-owned (cron jobs, doctor diagnostics, skill
//! frontmatter, quickstart descriptors); they stay in the runtime until
//! those field types have a foundation-crate home.

use serde::{Deserialize, Serialize};

pub use zeroclaw_rpc_proto::types::*;

// ── Re-exports: runtime types that already derive Serialize + Deserialize ──

pub use crate::cron::{CronJob, CronJobPatch, CronRun, DeliveryConfig, Schedule};
pub use crate::doctor::{DiagResult, Severity as DoctorSeverity};
pub use crate::quickstart::{
    AppliedAgent, FieldDescriptor, FieldSection, QuickstartError, QuickstartStep, Surface,
};
pub use crate::skills::frontmatter::SkillFrontmatter;

/// Project a provider safeguard-fallback notice onto its wire form. The
/// conversion stays in the runtime so the protocol crate does not depend on
/// providers. The classifier category never crosses the wire.
pub(crate) fn safeguard_fallback_wire(
    notice: &zeroclaw_providers::SafeguardFallbackNotice,
) -> SafeguardFallbackWire {
    use zeroclaw_providers::turn_accounting::{
        SafeguardFallbackDisplay, SafeguardFallbackKindLabel,
    };
    let display = SafeguardFallbackDisplay::from_notice_ref(notice);
    SafeguardFallbackWire {
        fallback_kind: match display.fallback_kind {
            SafeguardFallbackKindLabel::Server => SafeguardFallbackKindWire::Server,
            SafeguardFallbackKindLabel::Client => SafeguardFallbackKindWire::Client,
            SafeguardFallbackKindLabel::ClientServer => SafeguardFallbackKindWire::ClientServer,
        },
        requested_model: display.requested_model,
        served_model: display.served_model,
    }
}

// ── Derive helper ────────────────────────────────────────────────────
//
// Same shape as the proto crate's helper, minus the schema derive: the types
// below embed runtime-owned field types that carry no `JsonSchema`.

macro_rules! rpc_type {
    (
        $(#[$meta:meta])*
        pub struct $name:ident { $($body:tt)* }
    ) => {
        #[derive(Debug, Clone, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        $(#[$meta])*
        pub struct $name { $($body)* }
    };
}

// ══════════════════════════════════════════════════════════════════════
// ── Core ─────────────────────────────────────────────────────────────
// ══════════════════════════════════════════════════════════════════════

rpc_type! {
    pub struct DoctorRunResult {
        pub results: Vec<DiagResult>,
        pub summary: DoctorSummary,
        /// Resolved active log persistence path, if available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub log_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub timed_out_phase: Option<String>,
    }
}

// ══════════════════════════════════════════════════════════════════════
// ── Sessions ─────────────────────────────────────────────────────────
// ══════════════════════════════════════════════════════════════════════

rpc_type! {
    pub struct SessionNewParams {
        pub agent_alias: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cwd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub session_id: Option<String>,
        /// Accepted for wire compatibility and ignored. The session's shell
        /// environment is resolved from the calling connection's own TUI
        /// registration, so naming another connection's id here has no
        /// effect.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tui_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub exclude_memory: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub chat_mode: Option<ChatMode>,
        /// Closed user-facing harness identifier. The daemon validates this
        /// value and resolves all descriptive claims from host-owned state.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub interaction_surface: Option<crate::agent::prompt::InteractionSurface>,
        /// When true, skip the same-mode idle-sibling eviction normally
        /// performed on `session/new` for the calling TUI. Sent by
        /// multi-session-aware clients that manage sibling session lifecycle
        /// themselves. Absent or false preserves the eviction sweep.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub keep_siblings: Option<bool>,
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
    pub struct SessionPromptResult {
        pub session_id: String,
        pub stop_reason: String,
        pub content: String,
    }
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
        pub title: String,
    }
}

rpc_type! {
    pub struct SessionRenameResult {
        pub session_id: String,
        pub title: String,
    }
}

rpc_type! {
    /// `session/run-once` params: create a session, run one prompt, and
    /// close the session, in one call. The turn streams `session/update`
    /// notifications like `session/prompt`; the response carries the final
    /// result.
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
        pub created_at: String,
        pub last_activity: String,
        pub message_count: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent_alias: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub channel_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub creation_source: Option<String>,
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
#[serde(rename_all = "snake_case")]
pub enum MessageEntryKind {
    #[default]
    Message,
    ToolCall,
    ToolResult,
}

rpc_type! {
    pub struct MessageEntry {
        #[serde(default,skip_serializing_if="Option::is_none")]
        pub message_id: Option<String>,
        #[serde(default,skip_serializing_if="Vec::is_empty")]
        pub file_ids: Vec<String>,
        #[serde(default,skip_serializing_if="Vec::is_empty")]
        pub unavailable_parts: Vec<zeroclaw_api::session_events::UnavailableContentPart>,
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
    }
}

rpc_type! {
    pub struct SessionDeleteResult {
        pub session_id: String,
        pub deleted: bool,
        /// Native deletion closes the session; content erasure is a separate command.
        #[serde(default)]
        pub history_retained: bool,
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
    pub struct CronListResult {
        pub jobs: Vec<CronJob>,
    }
}

rpc_type! {
    /// Params for `cron/add`. Consolidates gateway `CronAddBody`.
    pub struct CronAddParams {
        pub agent: String,
        pub schedule: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tz: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub command: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub prompt: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub job_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub delivery: Option<DeliveryConfig>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub session_target: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub allowed_tools: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub delete_after_run: Option<bool>,
    }
}

rpc_type! {
    pub struct CronRunsResult {
        pub runs: Vec<CronRun>,
    }
}

// ══════════════════════════════════════════════════════════════════════
// ── Skills ───────────────────────────────────────────────────────────
// ══════════════════════════════════════════════════════════════════════

rpc_type! {
    /// Wire representation of a skill in a list. Consolidates gateway `SkillEntry`.
    pub struct SkillListEntry {
        pub bundle: String,
        pub name: String,
        pub directory: String,
        pub frontmatter: SkillFrontmatter,
    }
}

rpc_type! {
    pub struct SkillsListResult {
        pub skills: Vec<SkillListEntry>,
    }
}

rpc_type! {
    /// Consolidates gateway `SkillReadResponse`.
    pub struct SkillsReadResult {
        pub bundle: String,
        pub name: String,
        pub frontmatter: SkillFrontmatter,
        pub body: String,
    }
}

rpc_type! {
    pub struct SkillsWriteParams {
        pub bundle: String,
        pub name: String,
        pub frontmatter: SkillFrontmatter,
        #[serde(default)]
        pub body: String,
    }
}

// ══════════════════════════════════════════════════════════════════════
// ── Quickstart ───────────────────────────────────────────────────────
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
        pub application: Option<crate::config_application::ConfigApplicationStatus>,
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
        pub kind: zeroclaw_api::media::AttachmentKind,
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
    /// `events/history`: recent observer frames, oldest first.
    pub struct EventsHistoryResult {
        pub events: Vec<serde_json::Value>,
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

// ══════════════════════════════════════════════════════════════════════
// ── Session update notifications ─────────────────────────────────────
// ══════════════════════════════════════════════════════════════════════

/// Typed session update events pushed via `session/update` notifications.
/// Replaces the hand-built `notification_for_turn_event` function.
#[derive(Debug, Clone, Serialize, Deserialize)]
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

/// Wire-stable subset of [`crate::rpc::turn::TurnOutcome`] for
/// `TurnComplete`. `messages` is intentionally not on the wire — the TUI
/// rebuilds from streamed chunks.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TurnCompletionOutcome {
    Completed,
    Cancelled,
    Failed,
}

/// Which leg served a safeguard (refusal-triggered) fallback.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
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

impl From<&zeroclaw_providers::SafeguardFallbackNotice> for SafeguardFallbackWire {
    fn from(notice: &zeroclaw_providers::SafeguardFallbackNotice) -> Self {
        use zeroclaw_providers::SafeguardFallbackKind as K;
        Self {
            fallback_kind: match notice.kind {
                K::ServerSide => SafeguardFallbackKindWire::Server,
                K::ClientSide => SafeguardFallbackKindWire::Client,
                K::ClientAndServer => SafeguardFallbackKindWire::ClientServer,
            },
            requested_model: notice.requested_model.clone(),
            served_model: notice.served_model.clone(),
        }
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

pub use crate::quickstart::{
    AppliedAgent, FieldDescriptor, FieldSection, QuickstartError, QuickstartStep, Surface,
};
pub use zeroclaw_config::presets::BuilderSubmission;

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
        /// registry by [`crate::quickstart::snapshot_state`].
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
    pub struct QuickstartFieldsParams {
        pub section: FieldSection,
        pub type_key: String,
    }
}

rpc_type! {
    pub struct QuickstartFieldsResult {
        pub fields: Vec<FieldDescriptor>,
    }
}

/// Tagged enum — matches the HTTP route's `ValidateResult` shape so
/// the drift test can compare bytes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QuickstartValidateResult {
    Ok,
    Errors { errors: Vec<QuickstartError> },
}

/// Tagged enum — matches the HTTP route's `ApplyResult` shape.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QuickstartApplyResult {
    Applied {
        agent: AppliedAgent,
        /// `true` when the in-place daemon reload was signalled.
        /// `false` when no reload tx was attached (e.g. test harness)
        /// — caller must restart the daemon manually to pick up the
        /// change.
        daemon_restarted: bool,
    },
    Errors {
        errors: Vec<QuickstartError>,
    },
}

rpc_type! {
    pub struct QuickstartDismissParams {
        pub run_id: String,
        /// Surface that emitted the dismissal. Deserialised straight
        /// into the typed enum — no string-match at the boundary.
        pub surface: Surface,
        #[serde(default)]
        pub last_step: Option<QuickstartStep>,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn interaction_surface_is_closed_and_snake_case() {
        use crate::agent::prompt::InteractionSurface;

        assert_eq!(
            serde_json::to_value(InteractionSurface::ZerocodeCode).unwrap(),
            json!("zerocode_code")
        );
        assert_eq!(
            serde_json::from_value::<InteractionSurface>(json!("zerocode_code")).unwrap(),
            InteractionSurface::ZerocodeCode
        );
        assert!(
            serde_json::from_value::<InteractionSurface>(json!("client_authored_claims")).is_err()
        );
    }

    #[test]
    fn session_new_params_keep_siblings_round_trips_and_defaults_absent() {
        // Older clients omit the field entirely: it must parse as None and
        // serialize back out without a `keep_siblings` key.
        let legacy: SessionNewParams =
            serde_json::from_value(json!({ "agent_alias": "a" })).unwrap();
        assert_eq!(legacy.keep_siblings, None);
        assert_eq!(legacy.interaction_surface, None);
        let wire = serde_json::to_value(&legacy).unwrap();
        assert!(wire.get("keep_siblings").is_none());

        for keep in [true, false] {
            let params: SessionNewParams = serde_json::from_value(json!({
                "agent_alias": "a",
                "keep_siblings": keep,
            }))
            .unwrap();
            assert_eq!(params.keep_siblings, Some(keep));
            let wire = serde_json::to_value(&params).unwrap();
            assert_eq!(wire["keep_siblings"], json!(keep));
        }
    }

    #[test]
    fn quickstart_validate_result_ok_variant_uses_kind_tag() {
        let v = serde_json::to_value(QuickstartValidateResult::Ok).unwrap();
        assert_eq!(v, json!({"kind": "ok"}));
    }

    #[test]
    fn quickstart_validate_result_errors_variant_carries_payload() {
        // Just smoke-test the field structure — `QuickstartError` is owned
        // by `quickstart` and has its own coverage there.
        let v =
            serde_json::to_value(QuickstartValidateResult::Errors { errors: Vec::new() }).unwrap();
        assert_eq!(v["kind"], json!("errors"));
        assert!(v["errors"].is_array(), "got: {v}");
    }

    #[test]
    fn quickstart_apply_result_applied_variant_carries_daemon_flag() {
        // `daemon_restarted: false` is the test-harness contract — the web
        // surface reads this to decide whether to tell the user to restart
        // manually. Lock it. The variant is tagged (`"kind": "applied"`),
        // and the agent payload is snake_case.
        let v = serde_json::to_value(QuickstartApplyResult::Applied {
            agent: AppliedAgent {
                alias: "primary".into(),
                model_provider: "anthropic.claude".into(),
                risk_profile: "standard".into(),
                runtime_profile: "default".into(),
                channels: vec!["telegram.main".into()],
                memory_backend: "sqlite".into(),
            },
            daemon_restarted: false,
        })
        .unwrap();
        assert_eq!(v["kind"], json!("applied"));
        assert_eq!(v["daemon_restarted"], json!(false));
        assert_eq!(v["agent"]["alias"], json!("primary"));
    }

    #[test]
    fn safeguard_fallback_wire_maps_every_kind_and_drops_the_category() {
        use zeroclaw_providers::{SafeguardFallbackKind as K, SafeguardFallbackNotice};

        for (kind, wire) in [
            (K::ServerSide, "server"),
            (K::ClientSide, "client"),
            (K::ClientAndServer, "client_server"),
        ] {
            let notice = SafeguardFallbackNotice {
                kind,
                requested_model: "big".into(),
                served_model: "small".into(),
                category: Some("cyber".into()),
            };
            let v = serde_json::to_value(safeguard_fallback_wire(&notice)).unwrap();
            assert_eq!(
                v,
                json!({"fallback_kind": wire, "requested_model": "big", "served_model": "small"})
            );
        }
    }

    #[test]
    fn quickstart_dismiss_params_deserializes_with_optional_last_step() {
        // `last_step` is `#[serde(default)] Option<QuickstartStep>` — older
        // dismiss payloads omit it. Must default to `None` without error.
        let params: QuickstartDismissParams = serde_json::from_value(json!({
            "run_id": "r1",
            "surface": "tui"
        }))
        .unwrap();
        assert_eq!(params.run_id, "r1");
        assert_eq!(params.surface, Surface::Tui);
        assert!(params.last_step.is_none());
    }
}
