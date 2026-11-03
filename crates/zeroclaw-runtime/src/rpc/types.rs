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
