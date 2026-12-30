//! Hand-maintained mirrors for every type that crosses the JSON-RPC
//! wire between `zerocode` and the ZeroClaw daemon.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GoalStatusProjection {
    pub task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub objective: Option<String>,
    pub status: String,
    pub execution_epoch: i64,
    pub token_limit: Option<u64>,
    pub cost_limit_usd: Option<f64>,
    pub accounting_state: String,
    pub pause_reason: Option<String>,
    pub resumable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_totals: Option<GoalUsageTotals>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_input: Option<Box<GoalPendingInput>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GoalPendingInput {
    pub request_id: String,
    pub question: String,
    pub choices: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GoalUsageTotals {
    pub total_tokens: u64,
    pub cost_usd: Option<f64>,
    pub pricing_available: bool,
    pub ledger_complete: bool,
}

/// Hand-maintained wire mirror of the daemon's typed Goal failure reason.
/// ZeroCode stays RPC-only; the daemon remains authoritative for classification.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GoalFailureReason {
    AgentOperationFailed,
    ToolResultsUnpaired,
    EmptyAgentResponse,
    VerifierOperationFailed,
    VerifierResponseInvalid,
    AccountingIncomplete,
    PricingIncomplete,
    OperationOutcomeUnknown,
    ExecutorStartFailed,
    ExecutorFailed,
    CandidatePersistenceFailed,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", content = "status", rename_all = "snake_case")]
pub enum GoalResponse {
    Help,
    Disabled,
    Queued(GoalQueuedControl),
    Started(GoalStatusProjection),
    Status(GoalStatusProjection),
    Objective(String),
    ObjectiveUpdated,
    Budget(GoalStatusProjection),
    BudgetUpdated(GoalStatusProjection),
    Paused(GoalStatusProjection),
    AlreadyPaused(GoalStatusProjection),
    TransitionPending(GoalPendingAction),
    Resumed(GoalStatusProjection),
    Cancelled(GoalStatusProjection),
    AlreadyCancelled(GoalStatusProjection),
    NoCurrentGoal,
    SessionUnavailable,
    AlreadyActive,
    BudgetRequired,
    Terminal(GoalStatusProjection),
    Stale,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GoalPendingAction {
    Pause,
    Cancel,
}

/// Candidate-only mirror of the daemon's deferred-control acknowledgement.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GoalQueuedControl {
    Start,
    Resume,
    Pause,
    Budget,
    Objective,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionGoalResult {
    pub response: GoalResponse,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_wait: Option<GoalResumeWait>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GoalResumeWait {
    PreviousGoalTurn,
    BusySession,
    #[serde(other)]
    Unrecognized,
}

#[cfg(test)]
mod goal_wire_tests {
    use super::*;

    #[test]
    fn goal_status_projection_accepts_older_daemon_responses() {
        let raw = serde_json::json!({
            "task_id": "goal-1",
            "status": "paused",
            "execution_epoch": 4,
            "token_limit": 12_000,
            "cost_limit_usd": null,
            "accounting_state": "complete",
            "pause_reason": "needs_user_input",
            "resumable": true
        });

        let projection: GoalStatusProjection = serde_json::from_value(raw).unwrap();
        assert_eq!(projection.status, "paused");
        assert!(projection.usage_totals.is_none());
    }

    #[test]
    fn goal_status_projection_reads_known_incomplete_usage() {
        let raw = serde_json::json!({
            "task_id": "goal-fixture",
            "status": "failed",
            "execution_epoch": 2,
            "token_limit": null,
            "cost_limit_usd": null,
            "accounting_state": "missing",
            "pause_reason": null,
            "resumable": false,
            "usage_totals": {
                "total_tokens": 123456,
                "cost_usd": 1.25,
                "pricing_available": false,
                "ledger_complete": false
            }
        });
        let totals = serde_json::from_value::<GoalStatusProjection>(raw)
            .unwrap()
            .usage_totals
            .unwrap();
        assert_eq!(totals.total_tokens, 123_456);
        assert_eq!(totals.cost_usd, Some(1.25));
        assert!(!totals.pricing_available);
        assert!(!totals.ledger_complete);
    }

    #[test]
    fn goal_status_projection_omits_empty_detail_fields() {
        let projection = GoalStatusProjection {
            task_id: "goal-1".to_owned(),
            objective: None,
            status: "paused".to_owned(),
            execution_epoch: 4,
            token_limit: None,
            cost_limit_usd: None,
            accounting_state: "complete".to_owned(),
            pause_reason: None,
            resumable: true,
            usage_totals: None,
            pending_input: None,
        };

        let raw = serde_json::to_value(projection).expect("serialize Goal status projection");
        assert!(raw.get("pause_description").is_none());
        assert!(raw.get("blocker_messages").is_none());
        assert!(raw.get("usage_totals").is_none());
        assert!(raw.get("pending_input").is_none());
    }
}

// ── Initialize shapes ───────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommandDescriptor {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
}

// ── Doctor result shapes ────────────────────────────────────────

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DoctorSeverity {
    Ok,
    Warn,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct DoctorResultEntry {
    pub severity: DoctorSeverity,
    pub category: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct DoctorSummary {
    pub ok: usize,
    pub warnings: usize,
    pub errors: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct DoctorRunResult {
    pub results: Vec<DoctorResultEntry>,
    pub summary: DoctorSummary,
    /// Resolved active log persistence path from the daemon, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timed_out_phase: Option<String>,
}

#[cfg(test)]
mod doctor_wire_tests {
    use super::*;

    #[test]
    fn doctor_run_result_round_trips_canonical_rpc_shape() {
        let canonical_json = serde_json::json!({
            "results": [
                { "severity": "ok", "category": "config", "message": "config ok" },
                { "severity": "warn", "category": "workspace", "message": "workspace warning" },
                { "severity": "error", "category": "daemon", "message": "daemon error" }
            ],
            "summary": { "ok": 1, "warnings": 1, "errors": 1 }
        });
        let mirror: DoctorRunResult = serde_json::from_value(canonical_json.clone()).unwrap();

        assert_eq!(serde_json::to_value(&mirror).unwrap(), canonical_json);
    }
}

// ── Quickstart submission shapes ────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelProviderChoice {
    pub provider_type: String,
    pub alias: String,
    pub model: String,
    /// Round-trip of every field the daemon described in
    /// `quickstart/fields`, keyed by `FieldDescriptor.key`. The TUI
    /// does not know what these keys mean; the daemon authored them
    /// and consumes them on the way back.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub fields: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChannelQuickStart {
    pub channel_type: String,
    pub alias: String,
    /// Schema-keyed fields from `quickstart/fields`. ZeroCode's initialize
    /// handshake rejects daemon package-version mismatches before this wire
    /// shape can be submitted.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub fields: HashMap<String, String>,
}

#[cfg(test)]
mod quickstart_wire_tests {
    use super::*;

    #[test]
    fn channel_quickstart_wire_shape_matches_runtime_contract() {
        let channel = ChannelQuickStart {
            channel_type: "telegram".into(),
            alias: "ops".into(),
            fields: HashMap::from([("bot_token".into(), "123:ABC".into())]),
        };

        assert_eq!(
            serde_json::to_value(channel).expect("serialize channel"),
            serde_json::json!({
                "channel_type": "telegram",
                "alias": "ops",
                "fields": { "bot_token": "123:ABC" }
            })
        );
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentIdentity {
    pub name: String,
    pub system_prompt: String,
    pub personality_file: Option<String>,
    #[serde(default)]
    pub personality_files: Vec<QuickstartPersonalityFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuickstartPersonalityFile {
    pub filename: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuickstartPeerGroup {
    pub name: String,
    pub channel: String,
    #[serde(default)]
    pub external_peers: Vec<String>,
    #[serde(default)]
    pub ignore: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BuilderSubmission {
    pub model_provider: SelectorChoice<ModelProviderChoice>,
    pub risk_profile: SelectorChoice<String>,
    pub runtime_profile: SelectorChoice<String>,
    pub memory: SelectorChoice<MemoryBackendKind>,
    pub channels: Vec<SelectorChoice<ChannelQuickStart>>,
    #[serde(default)]
    pub peer_groups: Vec<QuickstartPeerGroup>,
    pub agent: AgentIdentity,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "mode", content = "value")]
pub enum SelectorChoice<T> {
    Existing(String),
    Fresh(T),
}

/// Memory backend for a fresh quickstart memory selection. It only travels
/// from zerocode to the daemon (`quickstart/apply`); the picker builds its
/// options from these variants, never from daemon data, so no daemon reply
/// is parsed into this type.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum MemoryBackendKind {
    None,
    #[default]
    Sqlite,
    Postgres,
    Qdrant,
    Markdown,
}

// ── Config explorer wire shapes ────────────────────────────────

/// Schema field-kind tag mirroring `zeroclaw_config::traits::PropKind`.
/// zerocode does not depend on `zeroclaw-config`, so adding a variant in
/// the schema must be mirrored here by hand: an unknown tag fails to
/// deserialize the whole `config/list` response.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PropKind {
    String,
    Bool,
    Integer,
    Float,
    Enum,
    AliasRef,
    StringArray,
    ObjectArray,
    Object,
    /// Container row for a secret key/value map (MCP `env`, `headers`, …).
    /// Entries are the sibling `<path>.<KEY>` rows.
    SecretMap,
}

impl PropKind {
    /// Wire name string, matching the canonical
    /// `zeroclaw_config::traits::PropKind::wire_name`. Used by the
    /// config explorer to render type hints.
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Bool => "bool",
            Self::Integer => "integer",
            Self::Float => "float",
            Self::Enum => "enum",
            Self::AliasRef => "alias_ref",
            Self::StringArray => "string_array",
            Self::ObjectArray => "object_array",
            Self::Object => "object",
            Self::SecretMap => "secret_map",
        }
    }
}

/// Alias namespace for reference scalars and arrays. Wire mirror of
/// `zeroclaw_config::traits::AliasSource`; zerocode does not depend on
/// `zeroclaw-config`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AliasSource {
    ModelProviders,
    TtsProviders,
    TranscriptionProviders,
    Channels,
    RiskProfiles,
    RuntimeProfiles,
    Agents,
    SkillBundles,
    KnowledgeBundles,
    McpBundles,
    McpServers,
}

/// Schema-defined config tab grouping. Mirrors
/// `zeroclaw_config::traits::ConfigTab`. `Default` is `None` — the
/// "flat list, no tab bar" state.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
pub enum ConfigTab {
    #[default]
    None,
    Connection,
    Advanced,
    Model,
    Behavior,
    General,
    Channels,
    Providers,
    Bundles,
    Cron,
    Tuning,
    Workspace,
    Memory,
    PeerGroups,
    Personality,
    Settings,
    Servers,
    Limits,
    Costs,
    Skills,
    Aliases,
}

impl ConfigTab {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Connection => "Connection",
            Self::Advanced => "Advanced",
            Self::Model => "Model",
            Self::Behavior => "Behavior",
            Self::General => "General",
            Self::Channels => "Channels",
            Self::Providers => "Providers",
            Self::Bundles => "Bundles",
            Self::Cron => "Cron",
            Self::Tuning => "Tuning",
            Self::Workspace => "Workspace",
            Self::Memory => "Memory",
            Self::PeerGroups => "Peer Groups",
            Self::Personality => "Personality",
            Self::Settings => "Settings",
            Self::Servers => "Servers",
            Self::Limits => "Limits",
            Self::Costs => "Costs",
            Self::Skills => "Skills",
            Self::Aliases => "Aliases",
        }
    }

    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

impl std::fmt::Display for ConfigTab {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// Setup facts supplied by the canonical config owner. Absence of this
/// metadata means requirements are unknown, not that a field is optional.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigFieldSetup {
    pub missing: bool,
}

/// Single config-property descriptor returned by `config/list` and
/// `config/sections`. Mirrors `zeroclaw_config::traits::ConfigFieldEntry`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigFieldEntry {
    pub path: String,
    pub category: String,
    pub kind: PropKind,
    pub type_hint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    pub populated: bool,
    pub is_secret: bool,
    #[serde(default)]
    pub is_env_overridden: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enum_variants: Vec<String>,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    #[serde(default, skip_serializing_if = "ConfigTab::is_none")]
    pub tab: ConfigTab,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias_source: Option<AliasSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup: Option<ConfigFieldSetup>,
}

/// Section-page shape returned by `config/sections`. Mirrors
/// `zeroclaw_config::sections::SectionShape`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SectionShape {
    DirectForm,
    OneTierAliasMap,
    TypedFamilyMap,
    BackendPicker,
}

// ── Filesystem RPC shapes ──────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FsListDirResponse {
    pub entries: Vec<FsEntry>,
    pub cwd: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FsEntry {
    pub name: String,
    pub full_path: String,
    pub is_dir: bool,
    pub is_hidden: bool,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtime: Option<u64>,
}

// ── Misc passthrough shapes ────────────────────────────────────

/// Params for an inbound `elicitation/create` request from the
/// daemon. The TUI receives this, surfaces the form to the user,
/// and responds through the JSON-RPC transport.
#[derive(Debug, Clone, Deserialize)]
pub struct ElicitationRequestParams {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub message: String,
    #[serde(rename = "requestedSchema")]
    pub requested_schema: Value,
}

/// A single option as parsed from the `oneOf` / `anyOf` schema. The
/// `const` field carries the wire id (`choice-<idx>`) and the
/// `title` field carries the human-readable label.
#[derive(Debug, Clone)]
pub struct ElicitationChoice {
    pub title: String,
}

/// Parsed shape of an inbound `requestedSchema` payload. Either
/// single-select (`Single`) or multi-select (`Multi`). The TUI uses
/// this to decide which modal to render. Unknown / malformed schemas
/// fall through as `None`.
#[derive(Debug, Clone)]
pub enum ElicitationShape {
    Single {
        choices: Vec<ElicitationChoice>,
    },
    Multi {
        choices: Vec<ElicitationChoice>,
        min_items: usize,
        max_items: usize,
    },
}

impl ElicitationShape {
    /// Best-effort decoder. The daemon always emits the
    /// `single_select_schema` / `multi_select_schema` shape from
    /// `zeroclaw-api`, so a return of `None` means a future schema
    /// shape we don't yet render — the TUI auto-cancels in that case.
    pub fn from_schema(schema: &Value) -> Option<Self> {
        let properties = schema.get("properties")?.as_object()?;
        let prop_schema = properties.values().next()?;

        // Multi-select: `type: array` with `items.anyOf`.
        if prop_schema.get("type").and_then(Value::as_str) == Some("array") {
            let items = prop_schema.get("items")?;
            let any_of = items.get("anyOf")?.as_array()?;
            let choices = parse_choice_options(any_of);
            let min_items = prop_schema
                .get("minItems")
                .and_then(Value::as_u64)
                .unwrap_or(1) as usize;
            let max_items = prop_schema
                .get("maxItems")
                .and_then(Value::as_u64)
                .unwrap_or(choices.len() as u64) as usize;
            return Some(Self::Multi {
                choices,
                min_items,
                max_items,
            });
        }

        // Single-select: `type: string` with `oneOf`.
        if prop_schema.get("type").and_then(Value::as_str) == Some("string") {
            let one_of = prop_schema.get("oneOf")?.as_array()?;
            let choices = parse_choice_options(one_of);
            if choices.is_empty() {
                return None;
            }
            return Some(Self::Single { choices });
        }

        None
    }
}

fn parse_choice_options(items: &[Value]) -> Vec<ElicitationChoice> {
    items
        .iter()
        .filter_map(|item| {
            let const_id = item.get("const")?.as_str()?.to_string();
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(&const_id)
                .to_string();
            Some(ElicitationChoice { title })
        })
        .collect()
}

#[cfg(test)]
mod elicitation_wire_tests {
    use super::*;

    #[test]
    fn request_params_round_trips_canonical_shape() {
        let raw = serde_json::json!({
            "sessionId": "sess-1",
            "mode": "form",
            "message": "Pick one",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "choice": {
                        "type": "string",
                        "oneOf": [
                            { "const": "choice-0", "title": "Apple" },
                            { "const": "choice-1", "title": "Banana" }
                        ]
                    }
                },
                "required": ["choice"]
            }
        });
        let params: ElicitationRequestParams = serde_json::from_value(raw).unwrap();
        assert_eq!(params.session_id, "sess-1");
        assert_eq!(params.message, "Pick one");
    }

    #[test]
    fn shape_decodes_single_select() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "choice": {
                    "type": "string",
                    "oneOf": [
                        { "const": "choice-0", "title": "Apple" },
                        { "const": "choice-1", "title": "Banana" }
                    ]
                }
            }
        });
        let shape = ElicitationShape::from_schema(&schema).expect("single");
        match shape {
            ElicitationShape::Single { choices } => {
                assert_eq!(choices.len(), 2);
                assert_eq!(choices[0].title, "Apple");
                assert_eq!(choices[1].title, "Banana");
            }
            other => panic!("expected Single, got {other:?}"),
        }
    }

    #[test]
    fn shape_decodes_multi_select() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "choices": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 2,
                    "items": {
                        "anyOf": [
                            { "const": "choice-0", "title": "Red" },
                            { "const": "choice-1", "title": "Green" },
                            { "const": "choice-2", "title": "Blue" }
                        ]
                    }
                }
            }
        });
        let shape = ElicitationShape::from_schema(&schema).expect("multi");
        match shape {
            ElicitationShape::Multi {
                choices,
                min_items,
                max_items,
            } => {
                assert_eq!(choices.len(), 3);
                assert_eq!(min_items, 1);
                assert_eq!(max_items, 2);
                assert_eq!(choices[2].title, "Blue");
            }
            other => panic!("expected Multi, got {other:?}"),
        }
    }

    #[test]
    fn shape_returns_none_on_unknown_schema() {
        let schema = serde_json::json!({ "type": "object", "properties": {} });
        assert!(ElicitationShape::from_schema(&schema).is_none());
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum PlanPriority {
    High,
    #[default]
    Medium,
    Low,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanEntry {
    pub content: String,
    #[serde(default)]
    pub status: PlanStatus,
    #[serde(default)]
    pub priority: PlanPriority,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "activeForm"
    )]
    pub active_form: Option<String>,
}

// ── TodoWrite plan wire tests ──────────────────────────────

#[cfg(test)]
mod plan_wire_tests {
    use super::*;

    #[test]
    fn plan_entry_deserializes_daemon_shape() {
        let raw = serde_json::json!({
            "content": "Analyze codebase",
            "status": "in_progress",
            "priority": "high",
            "activeForm": "Analyzing codebase"
        });
        let entry: PlanEntry = serde_json::from_value(raw).unwrap();
        assert_eq!(entry.content, "Analyze codebase");
        assert_eq!(entry.status, PlanStatus::InProgress);
        assert_eq!(entry.priority, PlanPriority::High);
        assert_eq!(entry.active_form.as_deref(), Some("Analyzing codebase"));
    }

    #[test]
    fn plan_entry_defaults_missing_optionals() {
        let raw = serde_json::json!({ "content": "x", "status": "pending" });
        let entry: PlanEntry = serde_json::from_value(raw).unwrap();
        assert_eq!(entry.priority, PlanPriority::Medium);
        assert_eq!(entry.active_form, None);
    }

    #[test]
    fn plan_entry_round_trips() {
        let entry = PlanEntry {
            content: "y".to_string(),
            status: PlanStatus::Completed,
            priority: PlanPriority::Low,
            active_form: None,
        };
        let v = serde_json::to_value(&entry).unwrap();
        assert_eq!(v["status"], "completed");
        assert_eq!(v["priority"], "low");
        assert!(v.get("activeForm").is_none());
        let back: PlanEntry = serde_json::from_value(v).unwrap();
        assert_eq!(back, entry);
    }
}

#[cfg(test)]
mod alias_source_wire_tests {
    use super::AliasSource;

    #[test]
    fn mcp_servers_alias_source_round_trips() {
        let source: AliasSource = serde_json::from_str("\"mcp_servers\"").unwrap();
        assert_eq!(source, AliasSource::McpServers);
        assert_eq!(serde_json::to_string(&source).unwrap(), "\"mcp_servers\"");
    }
}

// Config publication receipts and the daemon's bounded application ledger.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PublishedConfigRevision {
    pub epoch: String,
    pub sequence: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ConfigStatusResult {
    #[serde(default)]
    pub application: Option<ConfigApplicationStatus>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ConfigApplicationStatus {
    pub published_revision: PublishedConfigRevision,
    pub records: Vec<ConfigApplicationRecord>,
    pub record_limit: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ConfigApplicationRecord {
    pub path: Vec<String>,
    pub target: ConfigApplicationTarget,
    pub revision: PublishedConfigRevision,
    pub outcome: ConfigApplicationOutcome,
    #[serde(default)]
    pub reason: Option<ConfigApplicationReason>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConfigApplicationTarget {
    Daemon,
    Session {
        id: String,
        generation: u64,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConfigApplicationOutcome {
    Pending,
    AppliedLive,
    QueuedForReload,
    Rejected,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConfigApplicationReason {
    AwaitingAcknowledgement,
    DaemonReloadRequired,
    ChangeScopeUnavailable,
    TargetRetired,
    #[serde(other)]
    Unknown,
}
