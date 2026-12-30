use super::cron_common::{
    AT_DESCRIPTION, CRON_TZ_DESCRIPTION, cron_add_output, deserialize_schedule_arg,
};
use crate::cron::{self, DeliveryConfig, JobType, Schedule, SessionTarget};
use crate::security::SecurityPolicy;
use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use serde_json::{Value, json};
use std::sync::Arc;
use zeroclaw_api::conversation_binding::ConversationBinding;
use zeroclaw_api::runtime_traits::RuntimeAdapter;
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult};
use zeroclaw_config::schema::Config;

pub struct CronAddTool {
    config: Arc<Config>,
    security: Arc<SecurityPolicy>,
    runtime: Arc<dyn RuntimeAdapter>,
    /// Owning agent — the alias of the agent whose tool loop registered
    /// this tool instance. Cron jobs created here are validated against
    /// this agent's risk profile and run as this agent.
    agent_alias: String,
}

impl CronAddTool {
    pub fn new_with_runtime(
        config: Arc<Config>,
        security: Arc<SecurityPolicy>,
        agent_alias: impl Into<String>,
        runtime: Arc<dyn RuntimeAdapter>,
    ) -> Self {
        Self {
            config,
            security,
            runtime,
            agent_alias: agent_alias.into(),
        }
    }

    #[cfg(test)]
    pub fn new(
        config: Arc<Config>,
        security: Arc<SecurityPolicy>,
        agent_alias: impl Into<String>,
    ) -> Self {
        let runtime = Arc::from(
            crate::platform::create_runtime(&config.runtime)
                .expect("test config must construct its runtime"),
        );
        Self::new_with_runtime(config, security, agent_alias, runtime)
    }

    fn plain_string_schedule_error(raw: &str) -> Option<String> {
        let schedule = raw.trim();
        if schedule.starts_with('{') {
            return None;
        }

        let got = serde_json::to_string(schedule).unwrap_or_else(|_| "\"<invalid>\"".to_string());
        Some(format!(
            "Invalid schedule: expected a JSON object with a \"kind\" field, got plain string {got}. \
             Use one of: {{\"kind\":\"cron\",\"expr\":\"0 9 * * 1-5\"}}, \
             {{\"kind\":\"at\",\"at\":\"2025-12-31T23:59:00Z\"}}, \
             {{\"kind\":\"after\",\"after_seconds\":600}} for one-shot relative reminders, or \
             {{\"kind\":\"every\",\"every_ms\":3600000}}"
        ))
    }

    fn deserialize_cron_add_schedule_arg(value: &Value) -> Result<CronAddScheduleArg, String> {
        if let Some(normalized) = normalize_maybe_stringified_schedule_arg(value)?
            && normalized.get("kind").and_then(Value::as_str) == Some("after")
        {
            return CronAddScheduleArg::after_from_value(&normalized);
        }

        deserialize_schedule_arg(value).map(CronAddScheduleArg::Schedule)
    }

    fn enforce_mutation_allowed(&self, action: &str) -> Option<ToolResult> {
        if !self.security.can_act() {
            return Some(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!(
                    "Security policy: read-only mode, cannot perform '{action}'"
                )),
            });
        }

        if self.security.is_rate_limited() {
            return Some(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some("Rate limit exceeded: too many actions in the last hour".to_string()),
            });
        }

        if !self.security.record_action() {
            return Some(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some("Rate limit exceeded: action budget exhausted".to_string()),
            });
        }

        None
    }
}

fn normalize_maybe_stringified_schedule_arg(value: &Value) -> Result<Option<Value>, String> {
    match value {
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.starts_with('{') {
                serde_json::from_str(trimmed)
                    .map(Some)
                    .map_err(|err| format!("Invalid schedule: {err}"))
            } else {
                Ok(None)
            }
        }
        other => Ok(Some(other.clone())),
    }
}

enum CronAddScheduleArg {
    Schedule(Schedule),
    AfterSeconds(u64),
}

impl CronAddScheduleArg {
    fn after_from_value(value: &Value) -> Result<Self, String> {
        let after_seconds = value
            .get("after_seconds")
            .and_then(Value::as_u64)
            .ok_or_else(|| "Invalid schedule: after_seconds must be an integer > 0".to_string())?;
        if after_seconds == 0 {
            return Err("Invalid schedule: after_seconds must be > 0".to_string());
        }

        Ok(Self::AfterSeconds(after_seconds))
    }

    fn default_delete_after_run(&self) -> bool {
        matches!(
            self,
            Self::Schedule(Schedule::At { .. }) | Self::AfterSeconds(_)
        )
    }

    fn into_schedule(self) -> Result<Schedule, String> {
        match self {
            Self::Schedule(schedule) => Ok(schedule),
            Self::AfterSeconds(after_seconds) => {
                let after_seconds = i64::try_from(after_seconds)
                    .map_err(|_| "Invalid schedule: after_seconds is too large")?;
                let delay = ChronoDuration::try_seconds(after_seconds)
                    .ok_or("Invalid schedule: after_seconds is too large")?;
                let at = Utc::now().checked_add_signed(delay).ok_or_else(|| {
                    "Invalid schedule: after_seconds overflowed DateTime arithmetic".to_string()
                })?;
                Ok(Schedule::At { at })
            }
        }
    }
}

fn schedule_error_result(error: String) -> ToolResult {
    ToolResult {
        success: false,
        output: ToolOutput::default(),
        error: Some(error),
    }
}

#[async_trait]
impl Tool for CronAddTool {
    fn requires_unrestricted_principal(&self) -> bool {
        // This path uses agent authority without carrying the session owner.
        true
    }

    fn name(&self) -> &str {
        "cron_add"
    }

    fn description(&self) -> &str {
        crate::i18n::get_tool_description("cron_add").unwrap_or_default()
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Optional human-readable name for the job"
                },
                // NOTE: oneOf is correct for OpenAI-compatible APIs (including OpenRouter).
                // Gemini does not support oneOf in tool schemas; if Gemini native tool calling
                // is ever wired up, SchemaCleanr::clean_for_gemini must be applied before
                // tool specs are sent. See `zeroclaw_api::schema::SchemaCleanr::clean_for_gemini`.
                "schedule": {
                    "description": "When to run the job. Exactly one of four forms must be used. Prefer 'after' for relative one-shot reminders.",
                    "oneOf": [
                        {
                            "type": "object",
                            "description": "Cron expression schedule (repeating). Example: {\"kind\":\"cron\",\"expr\":\"0 9 * * 1-5\",\"tz\":\"America/New_York\"}",
                            "properties": {
                                "kind": { "type": "string", "enum": ["cron"] },
                                "expr": { "type": "string", "description": "Standard 5-field cron expression, e.g. '*/5 * * * *'" },
                                "tz": { "type": "string", "description": CRON_TZ_DESCRIPTION }
                            },
                            "required": ["kind", "expr"]
                        },
                        {
                            "type": "object",
                            "description": "One-shot schedule at a specific RFC3339 timestamp with explicit Z or offset. Example: {\"kind\":\"at\",\"at\":\"2025-12-31T23:59:00Z\"}",
                            "properties": {
                                "kind": { "type": "string", "enum": ["at"] },
                                "at": { "type": "string", "description": AT_DESCRIPTION }
                            },
                            "required": ["kind", "at"]
                        },
                        {
                            "type": "object",
                            "description": "One-shot relative delay in seconds. Prefer this for reminders like 'in 10 minutes' so the runtime resolves the live clock. Example: {\"kind\":\"after\",\"after_seconds\":600}",
                            "properties": {
                                "kind": { "type": "string", "enum": ["after"] },
                                "after_seconds": { "type": "integer", "minimum": 1, "description": "Delay from job creation time in seconds, e.g. 600 for 10 minutes" }
                            },
                            "required": ["kind", "after_seconds"]
                        },
                        {
                            "type": "object",
                            "description": "Repeating interval schedule in milliseconds. Example: {\"kind\":\"every\",\"every_ms\":3600000} runs every hour.",
                            "properties": {
                                "kind": { "type": "string", "enum": ["every"] },
                                "every_ms": { "type": "integer", "description": "Interval in milliseconds, e.g. 3600000 for every hour" }
                            },
                            "required": ["kind", "every_ms"]
                        }
                    ]
                },
                "job_type": {
                    "type": "string",
                    "enum": ["shell", "agent"],
                    "description": "Type of job: 'shell' runs a command, 'agent' runs the AI agent with a prompt"
                },
                "command": {
                    "type": "string",
                    "description": "Shell command to run (required when job_type is 'shell')"
                },
                "prompt": {
                    "type": "string",
                    "description": "Agent prompt to run on schedule (required when job_type is 'agent')"
                },
                "session_target": {
                    "type": "string",
                    "enum": ["isolated", "main"],
                    "description": crate::i18n::get_required_cli_string("tool-cron-add-param-session-target")
                },
                "model": {
                    "type": "string",
                    "description": "Optional model override for agent jobs, e.g. 'x-ai/grok-4-1-fast'"
                },
                "allowed_tools": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional allowlist of tool names for agent jobs. When omitted, cron-launched agent runs keep non-scheduler tools available but exclude scheduler mutation tools such as cron_add, cron_update, cron_remove, cron_run, and schedule. Include those names explicitly to opt back in."
                },
                "delivery": {
                    "type": "object",
                    "description": crate::i18n::get_required_tool_string("tool-cron-add-param-delivery"),
                    "properties": {
                        "mode": {
                            "type": "string",
                            "enum": ["none", "announce"],
                            "description": "'announce' sends output to the specified channel; 'none' disables delivery"
                        },
                        "channel": {
                            "type": "string",
                            "pattern": cron::cron_delivery_channel_pattern(),
                            "description": "Channel to deliver output to: either a channel type ('telegram') or a configured instance's composite key ('telegram.work'). Supported types: telegram, discord, slack, mattermost, matrix, xmpp, qq, whatsapp, webhook, lark, feishu, dingtalk, wechat, signal, email, nostr. From a chat turn this resolves to that conversation's own channel instance; pass the composite key to deliver elsewhere."
                        },
                        "to": {
                            "type": "string",
                            "description": "Destination ID: Discord channel ID, Telegram chat ID, Slack channel name, webhook recipient, etc."
                        },
                        "thread_id": {
                            "type": "string",
                            "description": "Optional thread/conversation identifier. Used by the webhook channel to route callbacks to the originating conversation; ignored by channels whose threading is implied by `to`."
                        },
                        "best_effort": {
                            "type": "boolean",
                            "description": "If true, a delivery failure does not fail the job itself. Defaults to true."
                        }
                    }
                },
                "delete_after_run": {
                    "type": "boolean",
                    "description": "If true, the job is automatically deleted after its first successful run. Defaults to true for one-shot 'at' and 'after' schedules."
                },
                "uses_memory": {
                    "type": "boolean",
                    "description": "If true (default), recall and inject memory context before agent job runs. Set to false for stateless digest/report jobs that should not accumulate or consume memory entries.",
                    "default": true
                }
            },
            "required": ["schedule"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        if !self.config.scheduler.enabled {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some("cron is disabled by config (scheduler.enabled=false)".to_string()),
            });
        }

        let schedule_arg = match args.get("schedule") {
            Some(v @ serde_json::Value::String(raw)) => {
                if let Some(error) = Self::plain_string_schedule_error(raw) {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(error),
                    });
                }

                match Self::deserialize_cron_add_schedule_arg(v) {
                    Ok(schedule) => schedule,
                    Err(error) => {
                        return Ok(ToolResult {
                            success: false,
                            output: ToolOutput::default(),
                            error: Some(error),
                        });
                    }
                }
            }
            Some(v) => match Self::deserialize_cron_add_schedule_arg(v) {
                Ok(schedule) => schedule,
                Err(error) => {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(error),
                    });
                }
            },
            None => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some("Missing 'schedule' parameter".to_string()),
                });
            }
        };

        let name = args
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);

        let job_type = match args.get("job_type").and_then(serde_json::Value::as_str) {
            Some("agent") => JobType::Agent,
            Some("shell") => JobType::Shell,
            Some(other) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!("Invalid job_type: {other}")),
                });
            }
            None => {
                // Infer agent only when prompt has non-blank content. A present
                // but null/empty/whitespace `prompt` key must not forge Agent
                // (and then fail "Missing 'prompt'") when a shell command is
                // supplied — match the content check used below for agent jobs.
                if args
                    .get("prompt")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|prompt| !prompt.trim().is_empty())
                {
                    JobType::Agent
                } else {
                    JobType::Shell
                }
            }
        };

        let default_delete_after_run = schedule_arg.default_delete_after_run();
        let delete_after_run = args
            .get("delete_after_run")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(default_delete_after_run);
        let approved = args
            .get("approved")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let delivery = match args.get("delivery").filter(|v| !v.is_null()) {
            Some(v) => match serde_json::from_value::<DeliveryConfig>(v.clone()) {
                Ok(cfg) => Some(cfg),
                Err(e) => {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(format!("Invalid delivery config: {e}")),
                    });
                }
            },
            None => None,
        };

        let result = match job_type {
            JobType::Shell => {
                let command = match args.get("command").and_then(serde_json::Value::as_str) {
                    Some(command) if !command.trim().is_empty() => command,
                    _ => {
                        return Ok(ToolResult {
                            success: false,
                            output: ToolOutput::default(),
                            error: Some("Missing 'command' for shell job".to_string()),
                        });
                    }
                };

                if let Err(reason) = cron::validate_shell_command_with_security(
                    self.runtime.as_ref(),
                    &self.security,
                    command,
                    approved,
                    &self.config.data_dir,
                ) {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(reason.to_string()),
                    });
                }

                if let Some(blocked) = self.enforce_mutation_allowed("cron_add") {
                    return Ok(blocked);
                }

                let schedule = match schedule_arg.into_schedule() {
                    Ok(schedule) => schedule,
                    Err(error) => return Ok(schedule_error_result(error)),
                };

                cron::add_shell_job_with_runtime(
                    &self.config,
                    self.runtime.as_ref(),
                    &self.security,
                    &self.agent_alias,
                    name,
                    schedule,
                    command,
                    delivery,
                    approved,
                )
            }
            JobType::Agent => {
                let prompt = match args.get("prompt").and_then(serde_json::Value::as_str) {
                    Some(prompt) if !prompt.trim().is_empty() => prompt,
                    _ => {
                        return Ok(ToolResult {
                            success: false,
                            output: ToolOutput::default(),
                            error: Some("Missing 'prompt' for agent job".to_string()),
                        });
                    }
                };

                let session_target = match args.get("session_target").filter(|v| !v.is_null()) {
                    Some(v) => match serde_json::from_value::<SessionTarget>(v.clone()) {
                        Ok(target) => target,
                        Err(e) => {
                            return Ok(ToolResult {
                                success: false,
                                output: ToolOutput::default(),
                                error: Some(format!("Invalid session_target: {e}")),
                            });
                        }
                    },
                    None => SessionTarget::Isolated,
                };

                let model = args
                    .get("model")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                let allowed_tools = match args.get("allowed_tools").filter(|v| !v.is_null()) {
                    Some(v) => match serde_json::from_value::<Vec<String>>(v.clone()) {
                        Ok(v) => {
                            if v.is_empty() {
                                None // Treat empty list same as unset
                            } else {
                                Some(v)
                            }
                        }
                        Err(e) => {
                            return Ok(ToolResult {
                                success: false,
                                output: ToolOutput::default(),
                                error: Some(format!("Invalid allowed_tools: {e}")),
                            });
                        }
                    },
                    None => None,
                };
                let uses_memory = args
                    .get("uses_memory")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(true);

                if let Some(blocked) = self.enforce_mutation_allowed("cron_add") {
                    return Ok(blocked);
                }

                let schedule = match schedule_arg.into_schedule() {
                    Ok(schedule) => schedule,
                    Err(error) => return Ok(schedule_error_result(error)),
                };

                // Only a `main` job is tied to a conversation, and only to
                // the one this call is being served in. That comes from state
                // the serving surface scoped around the turn; no argument to
                // this tool can select it.
                let conversation_binding = match session_target {
                    SessionTarget::Main => ConversationBinding::of_current_turn(&self.agent_alias),
                    SessionTarget::Isolated => None,
                };

                cron::add_agent_job_bound(
                    &self.config,
                    &self.agent_alias,
                    name,
                    schedule,
                    prompt,
                    session_target,
                    model,
                    delivery,
                    delete_after_run,
                    allowed_tools,
                    uses_memory,
                    conversation_binding.as_ref(),
                )
            }
        };

        match result {
            Ok(job) => Ok(ToolResult {
                success: true,
                output: serde_json::to_string_pretty(&cron_add_output(&job))?.into(),
                error: None,
            }),
            Err(e) => Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(e.to_string()),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::AutonomyLevel;
    use tempfile::TempDir;
    use zeroclaw_config::schema::Config;

    const TEST_AGENT: &str = "test-agent";

    async fn test_config(tmp: &TempDir) -> Arc<Config> {
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_test_agent(&mut config);
        tokio::fs::create_dir_all(&config.data_dir).await.unwrap();
        Arc::new(config)
    }

    fn test_security(cfg: &Config) -> Arc<SecurityPolicy> {
        Arc::new(
            SecurityPolicy::for_agent(cfg, TEST_AGENT).expect("test-agent has resolvable profiles"),
        )
    }

    fn seed_test_agent(config: &mut Config) {
        config
            .risk_profiles
            .entry(TEST_AGENT.to_string())
            .or_default();
        config
            .runtime_profiles
            .entry(TEST_AGENT.to_string())
            .or_default();
        config
            .providers
            .models
            .ensure("openrouter", TEST_AGENT)
            .expect("known family");
        config.agents.entry(TEST_AGENT.to_string()).or_insert(
            zeroclaw_config::schema::AliasedAgentConfig {
                model_provider: format!("openrouter.{TEST_AGENT}").into(),
                risk_profile: TEST_AGENT.into(),
                runtime_profile: TEST_AGENT.into(),
                ..Default::default()
            },
        );
    }

    #[tokio::test]
    async fn adds_shell_job() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);
        let result = tool
            .execute(json!({
                "schedule": { "kind": "cron", "expr": "*/5 * * * *" },
                "job_type": "shell",
                "command": "echo ok"
            }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        assert!(result.output.contains("next_run"));
    }

    #[tokio::test]
    async fn output_marks_missing_delivery_as_not_configured() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);
        let result = tool
            .execute(json!({
                "schedule": { "kind": "cron", "expr": "*/5 * * * *" },
                "job_type": "agent",
                "prompt": "remind me to take vitamin D"
            }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        let output: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(output["delivery"]["mode"], "none");
        assert_eq!(output["delivery_configured"], false);
    }

    #[tokio::test]
    async fn model_facing_contract_explains_missing_delivery() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        assert!(
            tool.description()
                .contains("only in supported channel turns with a reply target"),
            "cron_add description must preserve the supported-channel delivery default"
        );
        assert!(
            tool.description()
                .contains("no channel delivery is attempted"),
            "cron_add description must say undelivered output attempts no channel delivery"
        );
        assert!(
            tool.description().contains("delivery_configured=true"),
            "cron_add description must name the created-job evidence required before delivery claims"
        );
        assert_eq!(
            tool.description(),
            crate::i18n::get_tool_description("cron_add").unwrap_or_default(),
            "native cron_add specs must use the localized tool catalog"
        );
        let schema = tool.parameters_schema();
        let delivery_description = schema["properties"]["delivery"]["description"]
            .as_str()
            .unwrap_or_default();
        assert!(
            delivery_description.contains("no channel delivery is attempted"),
            "delivery schema must explain the no-destination fallback: {delivery_description}"
        );
        assert_eq!(
            delivery_description,
            crate::i18n::get_required_tool_string("tool-cron-add-param-delivery"),
            "delivery schema text must come from the localized tool catalog"
        );
    }

    #[tokio::test]
    async fn output_includes_timezone_confirmation_fields_for_explicit_cron_timezone() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);
        let result = tool
            .execute(json!({
                "schedule": { "kind": "cron", "expr": "0 9 * * 1-5", "tz": "America/New_York" },
                "job_type": "shell",
                "command": "echo ok"
            }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        let output: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(output["next_run"], output["next_run_utc"]);
        assert_eq!(output["schedule_timezone"], "America/New_York");
        assert_eq!(output["timezone_source"], "explicit");
        assert!(
            output["next_run_local"]
                .as_str()
                .is_some_and(|value| value.contains("T09:00:00")),
            "next_run_local should display the next run in the explicit schedule timezone: {output}"
        );
    }

    #[tokio::test]
    async fn output_identifies_runtime_local_fallback_when_cron_timezone_is_omitted() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);
        let result = tool
            .execute(json!({
                "schedule": { "kind": "cron", "expr": "*/5 * * * *" },
                "job_type": "shell",
                "command": "echo ok"
            }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        let output: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(output["timezone_source"], "runtime_local");
        assert_eq!(output["schedule_timezone"], "runtime local timezone");
        assert!(
            output["next_run_local"].as_str().is_some(),
            "next_run_local should be present for runtime-local cron schedules: {output}"
        );
    }

    #[tokio::test]
    async fn shell_job_persists_delivery() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);
        let result = tool
            .execute(json!({
                "schedule": { "kind": "cron", "expr": "*/5 * * * *" },
                "job_type": "shell",
                "command": "echo ok",
                "delivery": {
                    "mode": "announce",
                    "channel": "discord",
                    "to": "1234567890",
                    "best_effort": true
                }
            }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        let output: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(output["delivery"]["mode"], "announce");
        assert_eq!(output["delivery_configured"], true);

        let jobs = cron::list_jobs(&cfg).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].delivery.mode, "announce");
        assert_eq!(jobs[0].delivery.channel.as_deref(), Some("discord"));
        assert_eq!(jobs[0].delivery.to.as_deref(), Some("1234567890"));
        assert!(jobs[0].delivery.best_effort);
    }

    #[tokio::test]
    async fn blocks_disallowed_shell_command() {
        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_test_agent(&mut config);
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .allowed_commands = vec!["echo".into()];
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .level = AutonomyLevel::Supervised;
        tokio::fs::create_dir_all(&config.data_dir).await.unwrap();
        let cfg = Arc::new(config);
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "schedule": { "kind": "cron", "expr": "*/5 * * * *" },
                "job_type": "shell",
                "command": "curl https://example.com"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(result.error.unwrap_or_default().contains("not allowed"));
    }

    #[tokio::test]
    async fn blocks_mutation_in_read_only_mode() {
        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_test_agent(&mut config);
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .level = AutonomyLevel::ReadOnly;
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let cfg = Arc::new(config);
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "schedule": { "kind": "cron", "expr": "*/5 * * * *" },
                "job_type": "shell",
                "command": "echo ok"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        let error = result.error.unwrap_or_default();
        assert!(error.contains("read-only") || error.contains("not allowed"));
    }

    #[tokio::test]
    async fn blocks_add_when_rate_limited() {
        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_test_agent(&mut config);
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .level = AutonomyLevel::Full;
        config
            .runtime_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .max_actions_per_hour = 0;
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let cfg = Arc::new(config);
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "schedule": { "kind": "cron", "expr": "*/5 * * * *" },
                "job_type": "shell",
                "command": "echo ok"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(
            result
                .error
                .unwrap_or_default()
                .contains("Rate limit exceeded")
        );
        assert!(cron::list_jobs(&cfg).unwrap().is_empty());
    }

    #[tokio::test]
    async fn medium_risk_shell_command_requires_approval() {
        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_test_agent(&mut config);
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .allowed_commands = vec!["touch".into()];
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .level = AutonomyLevel::Supervised;
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let cfg = Arc::new(config);
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let denied = tool
            .execute(json!({
                "schedule": { "kind": "cron", "expr": "*/5 * * * *" },
                "job_type": "shell",
                "command": "touch cron-approval-test"
            }))
            .await
            .unwrap();
        assert!(!denied.success);
        assert!(
            denied
                .error
                .unwrap_or_default()
                .contains("explicit approval")
        );

        let approved = tool
            .execute(json!({
                "schedule": { "kind": "cron", "expr": "*/5 * * * *" },
                "job_type": "shell",
                "command": "touch cron-approval-test",
                "approved": true
            }))
            .await
            .unwrap();
        assert!(approved.success, "{:?}", approved.error);
    }

    #[tokio::test]
    async fn accepts_schedule_passed_as_json_string() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        // Simulate the LLM double-serializing the schedule: the value arrives
        // as a JSON string containing a JSON object, rather than an object.
        let result = tool
            .execute(json!({
                "schedule": r#"{"kind":"cron","expr":"*/5 * * * *"}"#,
                "job_type": "shell",
                "command": "echo string-schedule"
            }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        assert!(result.output.contains("next_run"));
    }

    #[tokio::test]
    async fn rejects_plain_string_schedule_with_actionable_error() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "schedule": "0 9 * * 1-5",
                "job_type": "shell",
                "command": "echo bad-schedule"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        let error = result.error.unwrap_or_default();
        assert!(error.contains("expected a JSON object"));
        assert!(error.contains("\"kind\""));
        assert!(error.contains("plain string \"0 9 * * 1-5\""));
        assert!(error.contains("{\"kind\":\"cron\",\"expr\":\"0 9 * * 1-5\"}"));
        assert!(error.contains("{\"kind\":\"at\",\"at\":\"2025-12-31T23:59:00Z\"}"));
        assert!(error.contains("{\"kind\":\"every\",\"every_ms\":3600000}"));
        assert!(!error.contains("internally tagged enum"));
    }

    #[tokio::test]
    async fn accepts_stringified_interval_schedule() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "schedule": r#"{"kind":"every","every_ms":60000}"#,
                "job_type": "shell",
                "command": "echo interval"
            }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
    }

    #[tokio::test]
    async fn accepts_relative_after_schedule_as_one_shot_at() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let before = chrono::Utc::now();
        let result = tool
            .execute(json!({
                "schedule": { "kind": "after", "after_seconds": 60 },
                "job_type": "agent",
                "prompt": "remind me to drink water"
            }))
            .await
            .unwrap();
        let after = chrono::Utc::now();

        assert!(result.success, "{:?}", result.error);
        let jobs = cron::list_jobs(&cfg).unwrap();
        assert_eq!(jobs.len(), 1);
        match jobs[0].schedule {
            Schedule::At { at } => {
                assert!(at >= before + chrono::Duration::seconds(60));
                assert!(at <= after + chrono::Duration::seconds(60));
                assert_eq!(jobs[0].next_run, at);
            }
            ref other => {
                panic!("after input should persist as one-shot at schedule, got {other:?}")
            }
        }
        assert!(jobs[0].delete_after_run);

        let schema = tool.parameters_schema();
        let delete_description = schema["properties"]["delete_after_run"]["description"]
            .as_str()
            .unwrap_or_default();
        assert!(delete_description.contains("'at' and 'after' schedules"));
    }

    #[tokio::test]
    async fn accepts_stringified_relative_after_schedule() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let before = chrono::Utc::now();
        let result = tool
            .execute(json!({
                "schedule": r#"{"kind":"after","after_seconds":60}"#,
                "job_type": "agent",
                "prompt": "remind me to drink water"
            }))
            .await
            .unwrap();
        let after = chrono::Utc::now();

        assert!(result.success, "{:?}", result.error);
        let jobs = cron::list_jobs(&cfg).unwrap();
        match jobs[0].schedule {
            Schedule::At { at } => {
                assert!(at >= before + chrono::Duration::seconds(60));
                assert!(at <= after + chrono::Duration::seconds(60));
            }
            ref other => panic!("after input should persist as an at schedule, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rejects_after_schedule_with_non_positive_delay() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "schedule": { "kind": "after", "after_seconds": 0 },
                "job_type": "agent",
                "prompt": "remind me"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(
            result
                .error
                .unwrap_or_default()
                .contains("after_seconds must be > 0")
        );
    }

    #[tokio::test]
    async fn rejects_after_schedule_beyond_a_duration_without_panicking() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        // i64::MAX fits the i64 conversion but not a chrono duration; the
        // second value is the smallest that does not fit.
        for after_seconds in [9_223_372_036_854_775_807_u64, 9_223_372_036_854_776] {
            let result = tool
                .execute(json!({
                    "schedule": { "kind": "after", "after_seconds": after_seconds },
                    "job_type": "agent",
                    "prompt": "remind me"
                }))
                .await
                .unwrap();

            assert!(!result.success, "{after_seconds}");
            assert_eq!(
                result.error.as_deref(),
                Some("Invalid schedule: after_seconds is too large"),
                "{after_seconds}"
            );
        }
        assert!(cron::list_jobs(&cfg).unwrap().is_empty());
    }

    /// The first fire time whose stored RFC 3339 text the cron store cannot
    /// read back; everything before it reads back.
    fn first_unreadable_fire_time() -> chrono::DateTime<Utc> {
        use chrono::TimeZone;
        Utc.with_ymd_and_hms(10000, 1, 1, 0, 0, 0).unwrap()
    }

    #[tokio::test]
    async fn rejects_after_schedule_the_store_could_not_read_back() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);
        // At least one second past it, however the clock moves meanwhile.
        let after_seconds =
            u64::try_from((first_unreadable_fire_time() - Utc::now()).num_seconds() + 1).unwrap();

        for (job_type, body) in [("shell", "command"), ("agent", "prompt")] {
            let result = tool
                .execute(json!({
                    "schedule": { "kind": "after", "after_seconds": after_seconds },
                    "job_type": job_type,
                    body: "echo ok"
                }))
                .await
                .unwrap();

            assert!(!result.success, "{job_type}");
            let error = result.error.unwrap_or_default();
            assert!(error.contains("too large"), "{job_type}: {error}");
        }
        assert!(cron::list_jobs(&cfg).unwrap().is_empty());
    }

    #[tokio::test]
    async fn accepts_after_schedule_up_to_the_last_fire_time_the_store_reads_back() {
        use chrono::Datelike;

        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);
        // An hour before the last readable second.
        let after_seconds =
            u64::try_from((first_unreadable_fire_time() - Utc::now()).num_seconds() - 3600)
                .unwrap();

        for (job_type, body) in [("shell", "command"), ("agent", "prompt")] {
            let result = tool
                .execute(json!({
                    "schedule": { "kind": "after", "after_seconds": after_seconds },
                    "job_type": job_type,
                    body: "echo ok"
                }))
                .await
                .unwrap();
            assert!(result.success, "{job_type}: {:?}", result.error);
        }
        let jobs = cron::list_jobs(&cfg).unwrap();
        assert_eq!(jobs.len(), 2);
        assert!(jobs.iter().all(|job| job.next_run.year() == 9999));
    }

    #[tokio::test]
    async fn accepts_stringified_schedule_with_timezone() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "schedule": r#"{"kind":"cron","expr":"*/30 9-15 * * 1-5","tz":"Asia/Shanghai"}"#,
                "job_type": "shell",
                "command": "echo tz-test"
            }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
    }

    #[tokio::test]
    async fn rejects_invalid_schedule() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "schedule": { "kind": "every", "every_ms": 0 },
                "job_type": "shell",
                "command": "echo nope"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(
            result
                .error
                .unwrap_or_default()
                .contains("every_ms must be > 0")
        );
    }

    #[tokio::test]
    async fn rejects_at_timestamp_without_explicit_offset_with_actionable_error() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "schedule": { "kind": "at", "at": "2026-05-18T09:00:00" },
                "job_type": "shell",
                "command": "echo at"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        let error = result.error.unwrap_or_default();
        assert!(
            error.contains("RFC3339 timestamp with explicit Z or offset"),
            "error should explain the explicit offset requirement: {error}"
        );
        assert!(error.contains("2026-05-18T09:00:00Z"));
        assert!(error.contains("2026-05-18T09:00:00-04:00"));
    }

    #[tokio::test]
    async fn agent_job_requires_prompt() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "schedule": { "kind": "cron", "expr": "*/5 * * * *" },
                "job_type": "agent"
            }))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(
            result
                .error
                .unwrap_or_default()
                .contains("Missing 'prompt'")
        );
    }

    #[tokio::test]
    async fn blank_or_null_prompt_without_job_type_infers_shell_when_command_present() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        for prompt in [json!(null), json!(""), json!("   ")] {
            let result = tool
                .execute(json!({
                    "schedule": { "kind": "cron", "expr": "*/5 * * * *" },
                    "command": "echo ok",
                    "prompt": prompt,
                }))
                .await
                .unwrap();
            assert!(
                result.success,
                "prompt={prompt:?} should infer shell, got error={:?}",
                result.error
            );
        }

        let jobs = cron::list_jobs(&cfg).unwrap();
        assert_eq!(jobs.len(), 3);
        assert!(jobs.iter().all(|job| job.command == "echo ok"));
    }

    #[tokio::test]
    async fn null_optional_fields_are_treated_as_omitted() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let shell = tool
            .execute(json!({
                "schedule": { "kind": "cron", "expr": "*/5 * * * *" },
                "command": "echo ok",
                "delivery": null,
            }))
            .await
            .unwrap();
        assert!(
            shell.success,
            "shell job with null delivery: {:?}",
            shell.error
        );

        let agent = tool
            .execute(json!({
                "schedule": { "kind": "cron", "expr": "*/5 * * * *" },
                "job_type": "agent",
                "prompt": "check status",
                "delivery": null,
                "session_target": null,
                "allowed_tools": null,
            }))
            .await
            .unwrap();
        assert!(
            agent.success,
            "agent job with null optionals: {:?}",
            agent.error
        );

        let jobs = cron::list_jobs(&cfg).unwrap();
        assert_eq!(jobs.len(), 2);
        let agent_job = jobs
            .iter()
            .find(|job| job.prompt.as_deref() == Some("check status"))
            .expect("agent job stored");
        assert_eq!(agent_job.session_target, SessionTarget::Isolated);
        assert_eq!(agent_job.allowed_tools, None);
    }

    #[tokio::test]
    async fn agent_job_persists_allowed_tools() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "schedule": { "kind": "cron", "expr": "*/5 * * * *" },
                "job_type": "agent",
                "prompt": "check status",
                "allowed_tools": ["file_read", "web_search"]
            }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);

        let jobs = cron::list_jobs(&cfg).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(
            jobs[0].allowed_tools,
            Some(vec!["file_read".into(), "web_search".into()])
        );
    }

    #[tokio::test]
    async fn empty_allowed_tools_stored_as_none() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "schedule": { "kind": "cron", "expr": "*/5 * * * *" },
                "job_type": "agent",
                "prompt": "check status",
                "allowed_tools": []
            }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);

        let jobs = cron::list_jobs(&cfg).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(
            jobs[0].allowed_tools, None,
            "empty allowed_tools should be stored as None"
        );
    }

    fn channel_conversation(
        agent: &str,
        key: &str,
    ) -> Option<zeroclaw_api::conversation_binding::ActiveConversation> {
        Some(zeroclaw_api::conversation_binding::ActiveConversation {
            surface: zeroclaw_api::conversation_binding::ConversationSurface::Channel,
            route: "telegram".to_string(),
            key: key.to_string(),
            agent_alias: agent.to_string(),
        })
    }

    /// Run `cron_add` for an agent job as a surface serving `conversation`
    /// would, and return the tool result with the binding stored for the job.
    async fn add_agent_job_in(
        cfg: &Arc<Config>,
        conversation: Option<zeroclaw_api::conversation_binding::ActiveConversation>,
        mut args: serde_json::Value,
    ) -> (ToolResult, Option<ConversationBinding>) {
        args["schedule"] = json!({ "kind": "cron", "expr": "*/5 * * * *" });
        args["job_type"] = json!("agent");
        args["prompt"] = json!("remind me to call Sam");
        let tool = CronAddTool::new(cfg.clone(), test_security(cfg), TEST_AGENT);
        let result = zeroclaw_api::TOOL_LOOP_ACTIVE_CONVERSATION
            .scope(conversation, tool.execute(args))
            .await
            .unwrap();
        assert!(result.success, "{:?}", result.error);
        let jobs = cron::list_jobs(cfg).unwrap();
        assert_eq!(jobs.len(), 1);
        let binding = cron::job_conversation_binding(cfg, &jobs[0].id).unwrap();
        (result, binding)
    }

    #[tokio::test]
    async fn main_job_records_the_conversation_it_is_created_from() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;

        let (result, binding) = add_agent_job_in(
            &cfg,
            channel_conversation(TEST_AGENT, "telegram_42_42"),
            json!({ "session_target": "main" }),
        )
        .await;

        assert_eq!(
            binding,
            Some(ConversationBinding {
                surface: zeroclaw_api::conversation_binding::ConversationSurface::Channel,
                route: "telegram".to_string(),
                key: "telegram_42_42".to_string(),
            })
        );
        // The binding is runtime-internal: neither the tool's answer nor the
        // job as listed carries the conversation key.
        assert!(!result.output.contains("telegram_42_42"));
        let listed = serde_json::to_string(&cron::list_jobs(&cfg).unwrap()).unwrap();
        assert!(!listed.contains("telegram_42_42"));
    }

    #[tokio::test]
    async fn isolated_job_records_no_conversation() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;

        let (_, binding) = add_agent_job_in(
            &cfg,
            channel_conversation(TEST_AGENT, "telegram_42_42"),
            json!({ "session_target": "isolated" }),
        )
        .await;

        assert_eq!(binding, None);
    }

    #[tokio::test]
    async fn main_job_created_outside_a_conversation_is_unbound() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;

        let (_, binding) = add_agent_job_in(&cfg, None, json!({ "session_target": "main" })).await;

        assert_eq!(binding, None);
    }

    #[tokio::test]
    async fn main_job_does_not_bind_another_agents_conversation() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;

        let (_, binding) = add_agent_job_in(
            &cfg,
            channel_conversation("another-agent", "telegram_42_42"),
            json!({ "session_target": "main" }),
        )
        .await;

        assert_eq!(binding, None);
    }

    #[tokio::test]
    async fn tool_arguments_cannot_choose_the_bound_conversation() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;

        let (_, binding) = add_agent_job_in(
            &cfg,
            channel_conversation(TEST_AGENT, "telegram_42_42"),
            json!({
                "session_target": "main",
                "conversation_binding": { "surface": "channel", "key": "telegram_99_99" },
                "conversation": "telegram_99_99",
                "session_key": "telegram_99_99"
            }),
        )
        .await;

        assert_eq!(
            binding.map(|binding| binding.key).as_deref(),
            Some("telegram_42_42")
        );
    }

    #[tokio::test]
    async fn allowed_tools_schema_documents_scheduler_mutation_default() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let schema = tool.parameters_schema();
        let description = schema["properties"]["allowed_tools"]["description"]
            .as_str()
            .unwrap_or_default();

        assert!(description.contains("exclude scheduler mutation tools"));
        assert!(description.contains("cron_add"));
        assert!(description.contains("opt back in"));
    }

    #[tokio::test]
    async fn delivery_schema_includes_supported_channels() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let schema = tool.parameters_schema();
        let pattern = schema["properties"]["delivery"]["properties"]["channel"]["pattern"]
            .as_str()
            .expect("delivery.channel must declare a pattern")
            .to_string();
        let channel = regex::Regex::new(&pattern).expect("delivery.channel pattern must compile");

        // Every supported type is still admitted on its own ...
        for supported in cron::CRON_DELIVERY_SCHEMA_CHANNELS {
            assert!(
                channel.is_match(supported),
                "{supported} must be a valid delivery channel"
            );
        }
        assert!(channel.is_match("dingtalk"));
        assert!(channel.is_match("wechat"));
        assert!(channel.is_match("signal"));
        assert!(channel.is_match("email"));
        assert!(channel.is_match("nostr"));
        assert!(channel.is_match("nostr.home"));
        assert!(channel.is_match("xmpp"));
        assert!(channel.is_match("xmpp.work"));
        assert!(channel.is_match("zulip"));
        assert!(channel.is_match("zulip.work"));
        assert!(!channel.is_match("xmpp."));
        assert!(!channel.is_match("xmpp.work.extra"));

        // ... and so is the composite key the description tells the model to use.
        assert!(
            channel.is_match("telegram.work"),
            "an aliased instance must satisfy the declared schema"
        );
        assert!(channel.is_match("discord.team-2"));
        assert!(channel.is_match("telegram.pa_telegram"));

        // Guidance is still machine-readable: unknown types stay rejected.
        assert!(!channel.is_match("sms"));
        assert!(!channel.is_match("telegram."));
        assert!(!channel.is_match("telegram.work.extra"));
    }

    #[tokio::test]
    async fn delivery_schema_includes_webhook_and_thread_id() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);
        let schema = tool.parameters_schema();

        let pattern = schema["properties"]["delivery"]["properties"]["channel"]["pattern"]
            .as_str()
            .expect("delivery.channel must declare a pattern");
        let channel = regex::Regex::new(pattern).expect("channel pattern must compile");
        assert!(
            channel.is_match("webhook"),
            "delivery.channel must admit webhook"
        );
        assert!(
            channel.is_match("whatsapp"),
            "delivery.channel must admit whatsapp"
        );

        let delivery_props = schema["properties"]["delivery"]["properties"]
            .as_object()
            .expect("delivery must have properties");
        assert!(
            delivery_props.contains_key("thread_id"),
            "delivery schema must expose thread_id so the webhook channel can route callbacks"
        );
    }

    #[tokio::test]
    async fn webhook_announce_job_persists_thread_id() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);
        let result = tool
            .execute(json!({
                "schedule": { "kind": "cron", "expr": "*/5 * * * *" },
                "job_type": "shell",
                "command": "echo ok",
                "delivery": {
                    "mode": "announce",
                    "channel": "webhook",
                    "to": "user-42",
                    "thread_id": "conv-99",
                    "best_effort": true
                }
            }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);

        let jobs = cron::list_jobs(&cfg).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].delivery.mode, "announce");
        assert_eq!(jobs[0].delivery.channel.as_deref(), Some("webhook"));
        assert_eq!(jobs[0].delivery.to.as_deref(), Some("user-42"));
        assert_eq!(jobs[0].delivery.thread_id.as_deref(), Some("conv-99"));
        assert!(jobs[0].delivery.best_effort);
    }

    #[tokio::test]
    async fn past_at_schedule_error_includes_clock_diagnostics() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronAddTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "schedule": { "kind": "at", "at": "2020-01-01T00:00:00Z" },
                "job_type": "shell",
                "command": "echo at"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        let error = result.error.unwrap_or_default();
        assert!(error.contains("'at' must be in the future"));
        assert!(error.contains("now_utc="), "{error}");
        assert!(error.contains("now_local="), "{error}");
        assert!(
            error.contains("at_utc=2020-01-01T00:00:00+00:00"),
            "{error}"
        );
        assert!(error.contains("at_local="), "{error}");
        assert!(error.contains("delta_seconds="), "{error}");
    }

    #[test]
    fn schema_does_not_advertise_self_approval() {
        // `approved` is runtime plumbing injected by the approval gate,
        // never a model-facing parameter.
        let tmp = tempfile::TempDir::new().unwrap();
        let cfg = Arc::new(Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        });
        let security = Arc::new(SecurityPolicy::from_risk_profile(
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            &cfg.data_dir,
        ));
        let tool = CronAddTool::new(cfg, security, TEST_AGENT);
        assert!(
            tool.parameters_schema()["properties"]
                .get("approved")
                .is_none()
        );
    }

    #[test]
    fn schedule_schema_is_oneof_with_cron_at_every_variants() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cfg = Arc::new(Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        });
        let security = Arc::new(SecurityPolicy::from_risk_profile(
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            &cfg.data_dir,
        ));
        let tool = CronAddTool::new(cfg, security, TEST_AGENT);
        let schema = tool.parameters_schema();

        // Top-level: schedule is required
        let top_required = schema["required"].as_array().expect("top-level required");
        assert!(top_required.iter().any(|v| v == "schedule"));

        // schedule is a oneOf with four variants: cron, at, after, every
        let one_of = schema["properties"]["schedule"]["oneOf"]
            .as_array()
            .expect("schedule.oneOf must be an array");
        assert_eq!(
            one_of.len(),
            4,
            "expected cron, at, after, and every variants"
        );

        let kinds: Vec<&str> = one_of
            .iter()
            .filter_map(|v| v["properties"]["kind"]["enum"][0].as_str())
            .collect();
        assert!(kinds.contains(&"cron"), "missing cron variant");
        assert!(kinds.contains(&"at"), "missing at variant");
        assert!(kinds.contains(&"after"), "missing after variant");
        assert!(kinds.contains(&"every"), "missing every variant");

        // Each variant declares its required fields and duration fields are typed integers.
        for variant in one_of {
            let kind = variant["properties"]["kind"]["enum"][0]
                .as_str()
                .expect("variant kind");
            let req: Vec<&str> = variant["required"]
                .as_array()
                .unwrap_or_else(|| panic!("{kind} variant must have required"))
                .iter()
                .filter_map(|v| v.as_str())
                .collect();
            assert!(
                req.contains(&"kind"),
                "{kind} variant missing 'kind' in required"
            );
            match kind {
                "cron" => assert!(req.contains(&"expr"), "cron variant missing 'expr'"),
                "at" => assert!(req.contains(&"at"), "at variant missing 'at'"),
                "after" => {
                    assert!(
                        req.contains(&"after_seconds"),
                        "after variant missing 'after_seconds'"
                    );
                    assert_eq!(
                        variant["properties"]["after_seconds"]["type"].as_str(),
                        Some("integer"),
                        "after_seconds must be typed as integer"
                    );
                    assert_eq!(
                        variant["properties"]["after_seconds"]["minimum"].as_i64(),
                        Some(1),
                        "after_seconds must declare a positive minimum"
                    );
                }
                "every" => {
                    assert!(
                        req.contains(&"every_ms"),
                        "every variant missing 'every_ms'"
                    );
                    assert_eq!(
                        variant["properties"]["every_ms"]["type"].as_str(),
                        Some("integer"),
                        "every_ms must be typed as integer"
                    );
                }
                _ => panic!("unexpected kind: {kind}"),
            }
        }

        let cron_variant = one_of
            .iter()
            .find(|variant| variant["properties"]["kind"]["enum"][0] == "cron")
            .expect("cron variant");
        let cron_tz_description = cron_variant["properties"]["tz"]["description"]
            .as_str()
            .expect("cron tz description");
        assert!(
            cron_tz_description.contains("runtime local timezone"),
            "cron tz description must match scheduler fallback: {cron_tz_description}"
        );
        assert!(
            cron_tz_description.contains("explicit IANA timezone"),
            "cron tz description should recommend explicit IANA timezones: {cron_tz_description}"
        );
        assert!(
            !cron_tz_description.contains("Defaults to UTC"),
            "cron tz description must not claim a UTC default"
        );

        let at_variant = one_of
            .iter()
            .find(|variant| variant["properties"]["kind"]["enum"][0] == "at")
            .expect("at variant");
        let at_description = at_variant["properties"]["at"]["description"]
            .as_str()
            .expect("at description");
        assert!(
            at_description.contains("RFC3339 timestamp with explicit Z or offset"),
            "at description should require explicit Z or offset: {at_description}"
        );
    }
}
