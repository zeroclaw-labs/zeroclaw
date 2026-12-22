use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use zeroclaw_config::schema::CronShellOutputFormat;

pub fn deserialize_maybe_stringified<T: serde::de::DeserializeOwned>(
    v: &serde_json::Value,
) -> Result<T, serde_json::Error> {
    // Fast path: value is already the right shape (object, array, etc.)
    match serde_json::from_value::<T>(v.clone()) {
        Ok(parsed) => Ok(parsed),
        Err(first_err) => {
            // If it's a string, try parsing the string as JSON first.
            if let Some(s) = v.as_str() {
                let s = s.trim();
                if (s.starts_with('{') || s.starts_with('['))
                    && let Ok(inner) = serde_json::from_str::<serde_json::Value>(s)
                {
                    return serde_json::from_value::<T>(inner);
                }
            }
            Err(first_err)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum JobType {
    #[default]
    Shell,
    Agent,
}

impl From<JobType> for &'static str {
    fn from(value: JobType) -> Self {
        match value {
            JobType::Shell => "shell",
            JobType::Agent => "agent",
        }
    }
}

impl rusqlite::types::FromSql for JobType {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        let text = value.as_str()?;
        JobType::try_from(text).map_err(|e| rusqlite::types::FromSqlError::Other(e.into()))
    }
}

impl TryFrom<&str> for JobType {
    type Error = String;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value.to_lowercase().as_str() {
            "shell" => Ok(JobType::Shell),
            "agent" => Ok(JobType::Agent),
            _ => Err(format!(
                "Invalid job type '{}'. Expected one of: 'shell', 'agent'",
                value
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum SessionTarget {
    #[default]
    Isolated,
    Main,
}

impl SessionTarget {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Isolated => "isolated",
            Self::Main => "main",
        }
    }

    /// Parse a session target, treating any non-`main` value (including typos)
    /// as isolated. Prefer [`Self::try_parse`] at user-input boundaries so an
    /// invalid value is rejected instead of silently becoming isolated.
    pub fn parse(raw: &str) -> Self {
        if raw.eq_ignore_ascii_case("main") {
            Self::Main
        } else {
            Self::Isolated
        }
    }

    /// Parse a session target from user input. `isolated` and `main` are
    /// accepted case-insensitively after trim; anything else is an error.
    pub fn try_parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "isolated" => Ok(Self::Isolated),
            "main" => Ok(Self::Main),
            _ => Err(format!(
                "Invalid session_target '{trimmed}'. Expected one of: 'isolated', 'main'"
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Schedule {
    Cron {
        expr: String,
        #[serde(default)]
        tz: Option<String>,
    },
    At {
        at: DateTime<Utc>,
    },
    Every {
        every_ms: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeliveryConfig {
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default = "default_true")]
    pub best_effort: bool,
    /// Slack `chat.postMessage` `unfurl_links` for this job's messages.
    /// `None` leaves Slack's default; other channels ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unfurl_links: Option<bool>,
    /// Slack `chat.postMessage` `unfurl_media` for this job's messages.
    /// `None` leaves Slack's default; other channels ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unfurl_media: Option<bool>,
}

impl Default for DeliveryConfig {
    fn default() -> Self {
        Self {
            mode: "none".to_string(),
            channel: None,
            to: None,
            thread_id: None,
            best_effort: true,
            unfurl_links: None,
            unfurl_media: None,
        }
    }
}

impl DeliveryConfig {
    /// The link-preview choice to carry on each delivered message.
    pub fn unfurl(&self) -> zeroclaw_api::channel::LinkUnfurl {
        zeroclaw_api::channel::LinkUnfurl {
            links: self.unfurl_links,
            media: self.unfurl_media,
        }
    }
}

pub fn default_true() -> bool {
    true
}

fn default_source() -> String {
    "imperative".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronJob {
    pub id: String,
    pub expression: String,
    pub schedule: Schedule,
    pub command: String,
    pub prompt: Option<String>,
    pub name: Option<String>,
    pub job_type: JobType,
    pub session_target: SessionTarget,
    pub model: Option<String>,
    /// Agent alias this job runs under. Empty when the row was written
    /// before the column existed and no agent has claimed it; the
    /// scheduler skips such rows with a warning rather than coercing
    /// them to a magic alias.
    #[serde(default)]
    pub agent_alias: String,
    pub enabled: bool,
    pub delivery: DeliveryConfig,
    pub delete_after_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<String>>,
    /// Whether to recall and inject memory context before this agent job runs.
    /// Defaults to `true`; set to `false` for stateless digest jobs that should
    /// not accumulate or consume memory entries.
    #[serde(default = "default_true")]
    pub uses_memory: bool,
    /// How the job was created: `"imperative"` (CLI/API) or `"declarative"` (config).
    #[serde(default = "default_source")]
    pub source: String,
    /// Output format for shell jobs. `"wrapped"` (default) or `"raw"`.
    /// Declarative jobs read this from `CronJobDecl.shell_output_format` in
    /// the config; imperative jobs read it from the stored field in the DB.
    #[serde(default)]
    pub shell_output_format: CronShellOutputFormat,
    pub created_at: DateTime<Utc>,
    pub next_run: DateTime<Utc>,
    pub last_run: Option<DateTime<Utc>>,
    pub last_status: Option<String>,
    pub last_output: Option<String>,
}

/// Whether a run with this persistence outcome was tied to a conversation:
/// it ran with that conversation's history, or was meant to and could not
/// reach it. Its output may then repeat what was said there, so only that
/// conversation may read it back.
pub(crate) fn persistence_ties_output(persistence: &str) -> bool {
    persistence != "not_bound"
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronRun {
    pub id: i64,
    pub job_id: String,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub status: String,
    pub output: Option<String>,
    pub duration_ms: Option<i64>,
    /// Execution axis of the separated run-outcome triple (`ok | error`).
    /// `None` on rows recorded before the triple existed.
    #[serde(default)]
    pub execution: Option<String>,
    /// Delivery axis (`not_required | delivered | failed | skipped`).
    /// `None` on rows recorded before the triple existed.
    #[serde(default)]
    pub delivery: Option<String>,
    /// Persistence axis (`not_bound | persisted | skipped | failed`). `None`
    /// on rows recorded before the triple existed.
    #[serde(default)]
    pub persistence: Option<String>,
    /// The initiating principal stamped at dispatch, verbatim — immune to
    /// later job renames or owner changes. `None` on rows recorded before
    /// provenance existed.
    #[serde(default)]
    pub principal: Option<zeroclaw_api::ingress::InternalPrincipal>,
    /// The executing agent's canonical alias at time of action. `None` on
    /// rows recorded before provenance existed.
    #[serde(default)]
    pub executing_agent: Option<String>,
    /// The job's `source` (`imperative` / `declarative`) at time of action;
    /// keeps a run row retained past its job's deletion reachable by the
    /// cleanup that owns that id space. `None` on rows recorded before
    /// provenance existed.
    #[serde(default)]
    pub job_source: Option<String>,
    /// Durable CURRENT cleanup owner: stamped as the executing agent at
    /// insert and re-pointed by agent renames, unlike the immutable
    /// `executing_agent` historical fact. Owner-scoped deletion and
    /// authorized retained-row reads key on this. How a `None` (pre-column
    /// row) resolves — live-job fallback or quarantine — is owned by the
    /// store's read/upgrade paths; see `list_runs_for_agent` and
    /// `initialize_schema` in `cron::store`.
    #[serde(default)]
    pub owner_agent: Option<String>,
}

impl CronRun {
    /// Whether this run was tied to a conversation. Rows recorded before the
    /// persistence outcome existed predate bound jobs and are not.
    pub fn ties_output_to_a_conversation(&self) -> bool {
        self.persistence
            .as_deref()
            .is_some_and(persistence_ties_output)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CronJobPatch {
    pub schedule: Option<Schedule>,
    pub command: Option<String>,
    pub prompt: Option<String>,
    pub name: Option<String>,
    pub enabled: Option<bool>,
    pub delivery: Option<DeliveryConfig>,
    pub model: Option<String>,
    pub session_target: Option<SessionTarget>,
    pub delete_after_run: Option<bool>,
    pub allowed_tools: Option<Vec<String>>,
    pub uses_memory: Option<bool>,
    pub shell_output_format: Option<CronShellOutputFormat>,
    /// The conversation this patch is being made from. Set by the calling
    /// surface from its own turn state; never read from a request or from
    /// tool arguments, and never written out. A patch that redirects a job
    /// bound to a conversation keeps that binding only when this names the
    /// same conversation; left `None`, as every caller outside a conversation
    /// leaves it, such a patch unbinds the job.
    #[serde(skip)]
    pub edited_from: Option<zeroclaw_api::conversation_binding::ConversationBinding>,
}

impl ::zeroclaw_api::attribution::Attributable for CronJob {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        let kind = match self.schedule {
            Schedule::Cron { .. } => ::zeroclaw_api::attribution::CronKind::Cron,
            Schedule::At { .. } => ::zeroclaw_api::attribution::CronKind::At,
            Schedule::Every { .. } => ::zeroclaw_api::attribution::CronKind::Interval,
        };
        ::zeroclaw_api::attribution::Role::Cron(kind)
    }
    fn alias(&self) -> &str {
        &self.id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserialize_schedule_from_object() {
        let val = serde_json::json!({"kind": "cron", "expr": "*/5 * * * *"});
        let sched = deserialize_maybe_stringified::<Schedule>(&val).unwrap();
        assert!(matches!(sched, Schedule::Cron { ref expr, .. } if expr == "*/5 * * * *"));
    }

    #[test]
    fn deserialize_schedule_from_string() {
        let val = serde_json::Value::String(r#"{"kind":"cron","expr":"*/5 * * * *"}"#.to_string());
        let sched = deserialize_maybe_stringified::<Schedule>(&val).unwrap();
        assert!(matches!(sched, Schedule::Cron { ref expr, .. } if expr == "*/5 * * * *"));
    }

    #[test]
    fn deserialize_schedule_string_with_tz() {
        let val = serde_json::Value::String(
            r#"{"kind":"cron","expr":"*/30 9-15 * * 1-5","tz":"Asia/Shanghai"}"#.to_string(),
        );
        let sched = deserialize_maybe_stringified::<Schedule>(&val).unwrap();
        match sched {
            Schedule::Cron { tz, .. } => assert_eq!(tz.as_deref(), Some("Asia/Shanghai")),
            _ => panic!("expected Cron variant"),
        }
    }

    #[test]
    fn deserialize_every_from_string() {
        let val = serde_json::Value::String(r#"{"kind":"every","every_ms":60000}"#.to_string());
        let sched = deserialize_maybe_stringified::<Schedule>(&val).unwrap();
        assert!(matches!(sched, Schedule::Every { every_ms: 60000 }));
    }

    #[test]
    fn deserialize_invalid_string_returns_error() {
        let val = serde_json::Value::String("not json at all".to_string());
        assert!(deserialize_maybe_stringified::<Schedule>(&val).is_err());
    }

    #[test]
    fn job_type_try_from_accepts_known_values_case_insensitive() {
        assert_eq!(JobType::try_from("shell").unwrap(), JobType::Shell);
        assert_eq!(JobType::try_from("SHELL").unwrap(), JobType::Shell);
        assert_eq!(JobType::try_from("agent").unwrap(), JobType::Agent);
        assert_eq!(JobType::try_from("AgEnT").unwrap(), JobType::Agent);
    }

    #[test]
    fn job_type_try_from_rejects_invalid_values() {
        assert!(JobType::try_from("").is_err());
        assert!(JobType::try_from("unknown").is_err());
    }

    #[test]
    fn session_target_try_parse_accepts_known_values_case_insensitive() {
        assert_eq!(
            SessionTarget::try_parse("isolated").unwrap(),
            SessionTarget::Isolated
        );
        assert_eq!(
            SessionTarget::try_parse("MAIN").unwrap(),
            SessionTarget::Main
        );
        assert_eq!(
            SessionTarget::try_parse("  main  ").unwrap(),
            SessionTarget::Main
        );
    }

    #[test]
    fn session_target_try_parse_rejects_empty_and_unknown_values() {
        assert!(SessionTarget::try_parse("").is_err());
        assert!(SessionTarget::try_parse("   ").is_err());
        let err = SessionTarget::try_parse("shared").unwrap_err();
        assert!(err.contains("session_target"));
        assert!(err.contains("isolated"));
        assert!(err.contains("main"));
    }

    #[test]
    fn session_target_parse_keeps_unknown_values_isolated_for_stored_rows() {
        assert_eq!(SessionTarget::parse("main"), SessionTarget::Main);
        assert_eq!(SessionTarget::parse("shared"), SessionTarget::Isolated);
        assert_eq!(SessionTarget::parse(""), SessionTarget::Isolated);
    }
}
