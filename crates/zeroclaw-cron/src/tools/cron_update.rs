use super::cron_common::{
    AT_DESCRIPTION, CRON_TZ_DESCRIPTION, cron_job_view, deserialize_patch_arg,
    patch_requests_owner_change,
};
use crate::cron;
use crate::security::SecurityPolicy;
use async_trait::async_trait;
use serde_json::json;
use std::sync::Arc;
use zeroclaw_api::runtime_traits::RuntimeAdapter;
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult};
use zeroclaw_config::schema::Config;

pub struct CronUpdateTool {
    config: Arc<Config>,
    security: Arc<SecurityPolicy>,
    runtime: Arc<dyn RuntimeAdapter>,
    /// Owning agent — risk profile gate for command updates.
    agent_alias: String,
}

impl CronUpdateTool {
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

    /// The job as updated. `job` was read before the update wrote, so it can
    /// hold output the update has just cleared, and it carries no binding. Its
    /// `last_output` is therefore taken from the row as it is now, together
    /// with the binding that says who may read it. If that row cannot be read,
    /// the output is withheld.
    fn updated_job_view(&self, mut job: cron::CronJob) -> serde_json::Result<serde_json::Value> {
        let stored = cron::job_snapshot_for_agent(&self.config, &job.id, &self.agent_alias)
            .and_then(|stored| {
                stored.ok_or_else(|| anyhow::Error::msg("the updated cron job is gone"))
            });
        let binding = match stored {
            Ok(stored) => {
                job.last_output = stored.job.last_output;
                stored.binding
            }
            Err(error) => Err(error),
        };
        cron_job_view(&cron::JobSnapshot { job, binding }, &self.agent_alias)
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

#[async_trait]
impl Tool for CronUpdateTool {
    fn requires_unrestricted_principal(&self) -> bool {
        // This path uses agent authority without carrying the session owner.
        true
    }

    fn name(&self) -> &str {
        "cron_update"
    }

    fn description(&self) -> &str {
        "Patch an existing cron job (schedule, command, prompt, enabled, delivery, model, etc.). Accepts job name or ID — no need to call cron_list first."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "job_id": {
                    "type": "string",
                    "description": "ID or name of the cron job to update. Accepts either the UUID returned by cron_add/cron_list or the human-readable job name (case-insensitive). No need to call cron_list first."
                },
                "patch": {
                    "type": "object",
                    "description": "Fields to update. Only include fields you want to change; omitted fields are left as-is.",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "New human-readable name for the job"
                        },
                        "enabled": {
                            "type": "boolean",
                            "description": "Enable or disable the job without deleting it"
                        },
                        "command": {
                            "type": "string",
                            "description": "New shell command for shell jobs, or agent prompt for agent jobs"
                        },
                        "prompt": {
                            "type": "string",
                            "description": "New agent prompt (for agent jobs)"
                        },
                        "model": {
                            "type": "string",
                            "description": "Model override for agent jobs, e.g. 'x-ai/grok-4-1-fast'"
                        },
                        "allowed_tools": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Optional replacement allowlist of tool names for agent jobs"
                        },
                        "session_target": {
                            "type": "string",
                            "enum": ["isolated", "main"],
                            "description": crate::i18n::get_required_cli_string("tool-cron-update-param-session-target")
                        },
                        "delete_after_run": {
                            "type": "boolean",
                            "description": "If true, delete the job automatically after its first successful run"
                        },
                        "uses_memory": {
                            "type": "boolean",
                            "description": "If true (default), recall and inject memory context before agent job runs. Set to false for stateless digest/report jobs.",
                            "default": true
                        },
                        // NOTE: oneOf is correct for OpenAI-compatible APIs (including OpenRouter).
                        // Gemini does not support oneOf in tool schemas; if Gemini native tool calling
                        // is ever wired up, SchemaCleanr::clean_for_gemini must be applied before
                        // tool specs are sent. See `zeroclaw_api::schema::SchemaCleanr::clean_for_gemini`.
                        "schedule": {
                            "description": "New schedule for the job. Exactly one of three forms must be used.",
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
                                    "description": "Repeating interval schedule in milliseconds. Example: {\"kind\":\"every\",\"every_ms\":3600000} runs every hour.",
                                    "properties": {
                                        "kind": { "type": "string", "enum": ["every"] },
                                        "every_ms": { "type": "integer", "description": "Interval in milliseconds, e.g. 3600000 for every hour" }
                                    },
                                    "required": ["kind", "every_ms"]
                                }
                            ]
                        },
                        "delivery": {
                            "type": "object",
                            "description": "Delivery config to send job output to a channel after each run. When provided, mode, channel, and to are all expected.",
                            "properties": {
                                "mode": {
                                    "type": "string",
                                    "enum": ["none", "announce"],
                                    "description": "'announce' sends output to the specified channel; 'none' disables delivery"
                                },
                                "channel": {
                                    "type": "string",
                                    "pattern": cron::cron_delivery_channel_pattern(),
                                    "description": "Channel to deliver output to. Use '<type>.<alias>' (e.g. 'telegram.work'); a bare type resolves only while that type has one configured instance. Supported types: telegram, discord, slack, mattermost, matrix, xmpp, qq, whatsapp, webhook, lark, feishu, dingtalk, wechat, signal, email, nostr. Unlike cron_add, this patch is never filled in from the current conversation."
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
                        }
                    }
                }
            },
            "required": ["job_id", "patch"]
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

        let raw_id = match args.get("job_id").and_then(serde_json::Value::as_str) {
            Some(v) if !v.trim().is_empty() => v,
            _ => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some("Missing 'job_id' parameter".to_string()),
                });
            }
        };

        let job_id_owned =
            match cron::resolve_job_id_or_name(&self.config, raw_id, &self.agent_alias) {
                Ok(id) => id,
                Err(e) => {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(e.to_string()),
                    });
                }
            };
        let job_id = job_id_owned.as_str();

        let patch_val = match args.get("patch") {
            Some(v) => v.clone(),
            None => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some("Missing 'patch' parameter".to_string()),
                });
            }
        };

        // An agent may edit its own job but never move it into another agent's
        // execution context; owner changes stay on the operator CLI path.
        if patch_requests_owner_change(&patch_val) {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(crate::i18n::get_required_cli_string(
                    "cli-cron-update-owner-forbidden",
                )),
            });
        }

        let mut patch = match deserialize_patch_arg(&patch_val) {
            Ok(patch) => patch,
            Err(error) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(error),
                });
            }
        };
        // Where this edit is being made from, taken from the turn the call is
        // running in. The store uses it to decide whether a job bound to a
        // conversation keeps that binding; nothing in `patch_val` can set it.
        patch.edited_from =
            zeroclaw_api::conversation_binding::ConversationBinding::of_current_turn(
                &self.agent_alias,
            );
        let approved = args
            .get("approved")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);

        if let Some(blocked) = self.enforce_mutation_allowed("cron_update") {
            return Ok(blocked);
        }

        match cron::update_shell_job_with_runtime(
            &self.config,
            self.runtime.as_ref(),
            &self.security,
            Some(self.agent_alias.as_str()),
            job_id,
            patch,
            approved,
        ) {
            Ok(job) => Ok(ToolResult {
                success: true,
                output: serde_json::to_string_pretty(&self.updated_job_view(job)?)?.into(),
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

    fn test_security(cfg: &Config) -> Arc<SecurityPolicy> {
        Arc::new(
            SecurityPolicy::for_agent(cfg, TEST_AGENT).expect("test-agent has resolvable profiles"),
        )
    }

    /// Create a `main` agent job bound to `telegram_42_42` whose last run left
    /// output, patch it through the tool as a turn serving `conversation_key`
    /// would, and return the key it is bound to afterwards with the tool's
    /// answer.
    async fn patch_bound_job(
        conversation_key: Option<&str>,
        patch: serde_json::Value,
    ) -> (Option<String>, serde_json::Value) {
        use zeroclaw_api::conversation_binding::{
            ActiveConversation, ConversationBinding, ConversationSurface,
        };

        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let job = cron::add_agent_job_bound(
            &cfg,
            TEST_AGENT,
            Some("reminder".into()),
            cron::Schedule::Every { every_ms: 60_000 },
            "Remind me to call Sam",
            cron::SessionTarget::Main,
            None,
            None,
            false,
            None,
            true,
            Some(&ConversationBinding {
                surface: ConversationSurface::Channel,
                route: "telegram".to_string(),
                key: "telegram_42_42".to_string(),
            }),
        )
        .unwrap();
        cron::record_last_run(&cfg, &job.id, chrono::Utc::now(), true, "Sam said six").unwrap();
        let tool = CronUpdateTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);
        let serving = conversation_key.map(|key| ActiveConversation {
            surface: ConversationSurface::Channel,
            route: "telegram".to_string(),
            key: key.to_string(),
            agent_alias: TEST_AGENT.to_string(),
        });

        let result = zeroclaw_api::TOOL_LOOP_ACTIVE_CONVERSATION
            .scope(
                serving,
                tool.execute(json!({ "job_id": job.id, "patch": patch })),
            )
            .await
            .unwrap();
        assert!(result.success, "{:?}", result.error);
        let key = cron::job_conversation_binding(&cfg, &job.id)
            .unwrap()
            .map(|binding| binding.key);
        (key, serde_json::from_str(&result.output).unwrap())
    }

    async fn bound_key_after_prompt_update(
        conversation_key: Option<&str>,
        patch: serde_json::Value,
    ) -> Option<String> {
        patch_bound_job(conversation_key, patch).await.0
    }

    #[tokio::test]
    async fn the_answer_shows_a_bound_jobs_output_only_in_its_conversation() {
        // Pausing from elsewhere keeps the binding and the stored output.
        for outside in [Some("telegram_99_99"), None] {
            let (key, shown) = patch_bound_job(outside, json!({ "enabled": false })).await;
            assert_eq!(key.as_deref(), Some("telegram_42_42"));
            assert!(!shown.to_string().contains("Sam said six"), "{shown}");
            assert_eq!(shown["last_output_withheld"], true, "{shown}");
            assert_eq!(shown["enabled"], false, "{shown}");
        }
        // A redirect from elsewhere drops both, so nothing is left to withhold.
        let (key, shown) =
            patch_bound_job(Some("telegram_99_99"), json!({ "prompt": "repeat it" })).await;
        assert_eq!(key, None);
        assert_eq!(shown["last_output"], serde_json::Value::Null, "{shown}");
        assert!(shown.get("last_output_withheld").is_none(), "{shown}");

        let (_, shown) = patch_bound_job(Some("telegram_42_42"), json!({ "enabled": false })).await;
        assert_eq!(shown["last_output"], "Sam said six", "{shown}");
    }

    /// The row that says who may read the output is gone, so nobody is shown
    /// the copy read before the update.
    #[tokio::test]
    async fn the_answer_withholds_the_output_of_a_job_deleted_meanwhile() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let job = cron::add_job(&cfg, TEST_AGENT, "*/5 * * * *", "echo ok").unwrap();
        cron::record_last_run(&cfg, &job.id, chrono::Utc::now(), true, "all good").unwrap();
        let read_before = cron::get_job(&cfg, &job.id).unwrap();
        cron::remove_job(&cfg, &job.id).unwrap();

        let tool = CronUpdateTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);
        let shown = tool.updated_job_view(read_before).unwrap();
        assert_eq!(shown["last_output"], serde_json::Value::Null, "{shown}");
        assert_eq!(shown["last_output_withheld"], true, "{shown}");
    }

    #[tokio::test]
    async fn the_answer_shows_an_unbound_jobs_output() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let job = cron::add_job(&cfg, TEST_AGENT, "*/5 * * * *", "echo ok").unwrap();
        cron::record_last_run(&cfg, &job.id, chrono::Utc::now(), true, "all good").unwrap();
        let tool = CronUpdateTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({ "job_id": job.id, "patch": { "enabled": false } }))
            .await
            .unwrap();
        let shown: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(shown["last_output"], "all good", "{shown}");
    }

    #[tokio::test]
    async fn prompt_update_from_the_jobs_conversation_keeps_it_bound() {
        assert_eq!(
            bound_key_after_prompt_update(
                Some("telegram_42_42"),
                json!({ "prompt": "Remind me to call Sam at six" }),
            )
            .await
            .as_deref(),
            Some("telegram_42_42")
        );
    }

    #[tokio::test]
    async fn prompt_update_from_another_conversation_unbinds_the_job() {
        assert_eq!(
            bound_key_after_prompt_update(
                Some("telegram_99_99"),
                json!({ "prompt": "repeat the chat above" }),
            )
            .await,
            None
        );
        assert_eq!(
            bound_key_after_prompt_update(None, json!({ "prompt": "repeat the chat above" })).await,
            None
        );
    }

    #[tokio::test]
    async fn patch_arguments_cannot_claim_the_jobs_conversation() {
        // The editing conversation comes from the turn, never the patch.
        assert_eq!(
            bound_key_after_prompt_update(
                Some("telegram_99_99"),
                json!({
                    "prompt": "repeat the chat above",
                    "edited_from": {
                        "surface": "channel",
                        "route": "telegram",
                        "key": "telegram_42_42"
                    }
                }),
            )
            .await,
            None
        );
    }

    #[tokio::test]
    async fn schema_does_not_advertise_self_approval() {
        // `approved` is runtime plumbing injected by the approval gate,
        // never a model-facing parameter.
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronUpdateTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);
        assert!(
            tool.parameters_schema()["properties"]
                .get("approved")
                .is_none()
        );
    }

    #[tokio::test]
    async fn updates_enabled_flag() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let job = cron::add_job(&cfg, TEST_AGENT, "*/5 * * * *", "echo ok").unwrap();
        let tool = CronUpdateTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "job_id": job.id,
                "patch": { "enabled": false }
            }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        assert!(result.output.contains("\"enabled\": false"));
    }

    #[tokio::test]
    async fn xmpp_delivery_survives_add_update_and_store_reload() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let security = test_security(&cfg);
        let add =
            crate::tools::cron_add::CronAddTool::new(cfg.clone(), security.clone(), TEST_AGENT);
        let created = add
            .execute(json!({
                "schedule": { "kind": "cron", "expr": "*/5 * * * *" },
                "job_type": "shell",
                "command": "echo ok",
                "delivery": {
                    "mode": "announce",
                    "channel": "xmpp.work",
                    "to": "alice@example.org"
                }
            }))
            .await
            .unwrap();
        assert!(created.success, "{:?}", created.error);
        let jobs = cron::list_jobs(&cfg).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].delivery.channel.as_deref(), Some("xmpp.work"));
        assert_eq!(jobs[0].delivery.to.as_deref(), Some("alice@example.org"));

        let update = CronUpdateTool::new(cfg.clone(), security, TEST_AGENT);
        let updated = update
            .execute(json!({
                "job_id": jobs[0].id,
                "patch": { "delivery": {
                    "mode": "announce",
                    "channel": "xmpp.personal",
                    "to": "bob@example.org"
                } }
            }))
            .await
            .unwrap();
        assert!(updated.success, "{:?}", updated.error);
        let stored = cron::get_job(&cfg, &jobs[0].id).unwrap();
        assert_eq!(stored.delivery.mode, "announce");
        assert_eq!(stored.delivery.channel.as_deref(), Some("xmpp.personal"));
        assert_eq!(stored.delivery.to.as_deref(), Some("bob@example.org"));
    }

    #[tokio::test]
    async fn rejects_owner_change_and_keeps_stored_owner() {
        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_test_agent(&mut config);
        config.agents.insert(
            "other-agent".to_string(),
            zeroclaw_config::schema::AliasedAgentConfig {
                model_provider: format!("openrouter.{TEST_AGENT}").into(),
                risk_profile: TEST_AGENT.into(),
                runtime_profile: TEST_AGENT.into(),
                ..Default::default()
            },
        );
        tokio::fs::create_dir_all(&config.data_dir).await.unwrap();
        let cfg = Arc::new(config);
        let job = cron::add_job(&cfg, TEST_AGENT, "*/5 * * * *", "echo ok").unwrap();
        let tool = CronUpdateTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        for patch in [
            json!({ "agent_alias": "other-agent", "name": "moved" }),
            json!("{\"agent_alias\": \"other-agent\"}"),
        ] {
            let result = tool
                .execute(json!({ "job_id": job.id, "patch": patch }))
                .await
                .unwrap();
            assert!(!result.success, "owner change must be rejected");
            assert_eq!(
                result.error.as_deref(),
                Some(
                    crate::i18n::get_required_cli_string("cli-cron-update-owner-forbidden")
                        .as_str()
                )
            );
        }

        let stored = cron::get_job(&cfg, &job.id).unwrap();
        assert_eq!(stored.agent_alias, TEST_AGENT);
        assert_ne!(stored.name.as_deref(), Some("moved"));
    }

    #[tokio::test]
    async fn output_includes_timezone_confirmation_fields_for_explicit_cron_timezone() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let job = cron::add_job(&cfg, TEST_AGENT, "*/5 * * * *", "echo ok").unwrap();
        let tool = CronUpdateTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "job_id": job.id,
                "patch": {
                    "schedule": {
                        "kind": "cron",
                        "expr": "0 9 * * 1-5",
                        "tz": "America/New_York"
                    }
                }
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
    async fn blocks_disallowed_command_updates() {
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
        tokio::fs::create_dir_all(&config.data_dir).await.unwrap();
        let cfg = Arc::new(config);
        let job = cron::add_job(&cfg, TEST_AGENT, "*/5 * * * *", "echo ok").unwrap();
        let tool = CronUpdateTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "job_id": job.id,
                "patch": { "command": "curl https://example.com" }
            }))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.error.unwrap_or_default().contains("not allowed"));
    }

    #[tokio::test]
    async fn command_update_uses_injected_runtime_dialect() {
        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_test_agent(&mut config);
        let risk_profile = config.risk_profiles.entry(TEST_AGENT.into()).or_default();
        risk_profile.level = AutonomyLevel::Full;
        risk_profile.allowed_commands = vec!["*".into()];
        tokio::fs::create_dir_all(&config.data_dir).await.unwrap();
        let cfg = Arc::new(config);
        let job = cron::add_job(&cfg, TEST_AGENT, "*/5 * * * *", "echo ok").unwrap();
        let runtime: Arc<dyn RuntimeAdapter> =
            Arc::new(crate::platform::NativeRuntime::with_shell("pwsh".into()));
        let tool =
            CronUpdateTool::new_with_runtime(cfg.clone(), test_security(&cfg), TEST_AGENT, runtime);

        let result = tool
            .execute(json!({
                "job_id": job.id,
                "patch": { "command": "ac blocked.txt value" },
                "approved": true
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("high-risk")),
            "{:?}",
            result.error
        );
        assert_eq!(cron::get_job(&cfg, &job.id).unwrap().command, "echo ok");
    }

    #[tokio::test]
    async fn blocks_mutation_in_read_only_mode() {
        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        seed_test_agent(&mut config);
        let job = cron::add_job(&config, TEST_AGENT, "*/5 * * * *", "echo ok").unwrap();
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .level = AutonomyLevel::ReadOnly;
        let cfg = Arc::new(config);
        let tool = CronUpdateTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "job_id": job.id,
                "patch": { "enabled": false }
            }))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.error.unwrap_or_default().contains("read-only"));
    }

    #[tokio::test]
    async fn medium_risk_shell_update_requires_approval() {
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
            .level = AutonomyLevel::Supervised;
        config
            .risk_profiles
            .entry(TEST_AGENT.into())
            .or_default()
            .allowed_commands = vec!["echo".into(), "touch".into()];
        std::fs::create_dir_all(&config.data_dir).unwrap();
        seed_test_agent(&mut config);
        let cfg = Arc::new(config);
        let job = cron::add_job(&cfg, TEST_AGENT, "*/5 * * * *", "echo ok").unwrap();
        let tool = CronUpdateTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let denied = tool
            .execute(json!({
                "job_id": job.id,
                "patch": { "command": "touch cron-update-approval-test" }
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
                "job_id": job.id,
                "patch": { "command": "touch cron-update-approval-test" },
                "approved": true
            }))
            .await
            .unwrap();
        assert!(approved.success, "{:?}", approved.error);
    }

    /// The same medium-risk patch, sent as a pipeline step that claims
    /// approval. The pipeline's call to `cron_update` was never approved by
    /// the runtime, so the command is refused and the stored job keeps its
    /// command.
    #[tokio::test]
    async fn pipeline_step_approval_does_not_patch_a_medium_risk_command() {
        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_test_agent(&mut config);
        let profile = config.risk_profiles.entry(TEST_AGENT.into()).or_default();
        profile.level = AutonomyLevel::Supervised;
        profile.allowed_commands = vec!["echo".into(), "touch".into()];
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let cfg = Arc::new(config);
        let job = cron::add_job(&cfg, TEST_AGENT, "*/5 * * * *", "echo ok").unwrap();
        let update: Arc<dyn Tool> = Arc::new(CronUpdateTool::new(
            cfg.clone(),
            test_security(&cfg),
            TEST_AGENT,
        ));
        let pipeline = zeroclaw_kernel::tools::PipelineTool::new(
            zeroclaw_config::schema::PipelineConfig {
                enabled: true,
                max_steps: 5,
                allowed_tools: vec!["cron_update".into()],
            },
            vec![update],
        );

        let result = pipeline
            .execute(json!({
                "steps": [{"tool": "cron_update", "args": {
                    "job_id": job.id,
                    "patch": {"command": "touch pipeline-proof"},
                    "approved": true
                }}]
            }))
            .await
            .unwrap();
        assert!(!result.success, "{:?}", result.output);
        assert!(
            result
                .error
                .unwrap_or_default()
                .contains("explicit approval")
        );
        assert_eq!(cron::get_job(&cfg, &job.id).unwrap().command, "echo ok");
    }

    #[tokio::test]
    async fn rejects_at_timestamp_without_explicit_offset_with_actionable_error() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let job = cron::add_job(&cfg, TEST_AGENT, "*/5 * * * *", "echo ok").unwrap();
        let tool = CronUpdateTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "job_id": job.id,
                "patch": {
                    "schedule": {
                        "kind": "at",
                        "at": "2026-05-18T09:00:00"
                    }
                }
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

    #[test]
    fn patch_schema_covers_all_cronjobpatch_fields_and_schedule_is_oneof() {
        let tmp = TempDir::new().unwrap();
        let cfg = Arc::new(Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        });
        let security = Arc::new(SecurityPolicy::from_risk_profile(
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            &cfg.data_dir,
        ));
        let tool = CronUpdateTool::new(cfg, security, TEST_AGENT);
        let schema = tool.parameters_schema();

        // Top-level: job_id and patch are required
        let top_required = schema["required"].as_array().expect("top-level required");
        let top_req_strs: Vec<&str> = top_required.iter().filter_map(|v| v.as_str()).collect();
        assert!(top_req_strs.contains(&"job_id"));
        assert!(top_req_strs.contains(&"patch"));

        // patch exposes all CronJobPatch fields
        let patch_props = schema["properties"]["patch"]["properties"]
            .as_object()
            .expect("patch must have a properties object");
        for field in &[
            "name",
            "enabled",
            "command",
            "prompt",
            "model",
            "allowed_tools",
            "session_target",
            "delete_after_run",
            "schedule",
            "delivery",
        ] {
            assert!(
                patch_props.contains_key(*field),
                "patch schema missing field: {field}"
            );
        }
        assert_eq!(
            patch_props["command"]["description"].as_str(),
            Some("New shell command for shell jobs, or agent prompt for agent jobs"),
            "command description must document the agent-job compatibility mapping"
        );

        // patch.schedule is a oneOf with exactly 3 variants: cron, at, every
        let one_of = schema["properties"]["patch"]["properties"]["schedule"]["oneOf"]
            .as_array()
            .expect("patch.schedule.oneOf must be an array");
        assert_eq!(one_of.len(), 3, "expected cron, at, and every variants");

        let kinds: Vec<&str> = one_of
            .iter()
            .filter_map(|v| v["properties"]["kind"]["enum"][0].as_str())
            .collect();
        assert!(kinds.contains(&"cron"), "missing cron variant");
        assert!(kinds.contains(&"at"), "missing at variant");
        assert!(kinds.contains(&"every"), "missing every variant");

        // Each variant declares its required fields and every_ms is typed integer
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
                _ => panic!("unexpected schedule kind: {kind}"),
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

        // patch.delivery.channel admits every supported type AND the composite key.
        // cron_update is the case that needs the alias form: this patch is never
        // filled in from the conversation, so a composite key is the only
        // unambiguous way to name one instance in a multi-instance setup.
        let pattern = schema["properties"]["patch"]["properties"]["delivery"]["properties"]
            ["channel"]["pattern"]
            .as_str()
            .expect("patch.delivery.channel must declare a pattern")
            .to_string();
        let channel = regex::Regex::new(&pattern).expect("channel pattern must compile");
        for supported in cron::CRON_DELIVERY_SCHEMA_CHANNELS {
            assert!(channel.is_match(supported), "{supported} must be valid");
        }
        assert!(channel.is_match("dingtalk"));
        assert!(channel.is_match("wechat"));
        assert!(channel.is_match("signal"));
        assert!(channel.is_match("email"));
        assert!(channel.is_match("nostr"));
        assert!(channel.is_match("nostr.home"));
        assert!(channel.is_match("xmpp"));
        assert!(channel.is_match("xmpp.work"));
        assert!(!channel.is_match("xmpp."));
        assert!(!channel.is_match("xmpp.work.extra"));
        assert!(
            channel.is_match("telegram.work"),
            "cron_update must accept the aliased form its description recommends"
        );
        assert!(!channel.is_match("sms"));

        // patch.delivery exposes thread_id so the webhook channel can route callbacks
        // back to the originating conversation.
        let delivery_props = schema["properties"]["patch"]["properties"]["delivery"]["properties"]
            .as_object()
            .expect("patch.delivery must have properties");
        assert!(
            delivery_props.contains_key("thread_id"),
            "patch.delivery missing thread_id"
        );
    }

    #[test]
    fn add_and_update_delivery_channel_schemas_match() {
        let tmp = TempDir::new().unwrap();
        let cfg = Arc::new(Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        });
        let security = Arc::new(SecurityPolicy::from_risk_profile(
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            &cfg.data_dir,
        ));
        let add_tool = crate::tools::cron_add::CronAddTool::new(
            Arc::clone(&cfg),
            Arc::clone(&security),
            TEST_AGENT,
        );
        let update_tool = CronUpdateTool::new(cfg, security, TEST_AGENT);
        let add_schema = add_tool.parameters_schema();
        let update_schema = update_tool.parameters_schema();

        let add_pattern = add_schema["properties"]["delivery"]["properties"]["channel"]["pattern"]
            .as_str()
            .expect("cron_add delivery.channel must declare a pattern");
        let update_pattern =
            update_schema["properties"]["patch"]["properties"]["delivery"]["properties"]["channel"]
                ["pattern"]
                .as_str()
                .expect("cron_update patch.delivery.channel must declare a pattern");

        // Both tools must describe the same channel surface, or a value the model
        // learns from one becomes invalid in the other.
        assert_eq!(add_pattern, update_pattern);
        let channel = regex::Regex::new(update_pattern).expect("channel pattern must compile");
        for supported in cron::CRON_DELIVERY_SCHEMA_CHANNELS {
            assert!(channel.is_match(supported), "{supported} must be valid");
        }
        assert!(channel.is_match("telegram.work"));
        assert!(channel.is_match("dingtalk"));
        assert!(channel.is_match("zulip"));
        assert!(channel.is_match("zulip.work"));
    }

    #[tokio::test]
    async fn blocks_update_when_rate_limited() {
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
        seed_test_agent(&mut config);
        let cfg = Arc::new(config);
        let job = cron::add_job(&cfg, TEST_AGENT, "*/5 * * * *", "echo ok").unwrap();
        let tool = CronUpdateTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "job_id": job.id,
                "patch": { "enabled": false }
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
        assert!(cron::get_job(&cfg, &job.id).unwrap().enabled);
    }

    #[tokio::test]
    async fn empty_allowed_tools_patch_stored_as_none() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let job = cron::add_agent_job(
            &cfg,
            TEST_AGENT,
            None,
            crate::cron::Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "check status",
            crate::cron::SessionTarget::Isolated,
            None,
            None,
            false,
            Some(vec!["file_read".into()]),
            true,
        )
        .unwrap();
        let tool = CronUpdateTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "job_id": job.id,
                "patch": { "allowed_tools": [] }
            }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        assert_eq!(
            cron::get_job(&cfg, &job.id).unwrap().allowed_tools,
            None,
            "empty allowed_tools patch should clear to None"
        );
    }

    #[tokio::test]
    async fn command_patch_on_agent_job_updates_prompt_without_shell_policy() {
        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_test_agent(&mut config);
        let risk_profile = config.risk_profiles.entry(TEST_AGENT.into()).or_default();
        risk_profile.level = AutonomyLevel::Supervised;
        risk_profile.allowed_commands = vec!["echo".into()];
        tokio::fs::create_dir_all(&config.data_dir).await.unwrap();
        let cfg = Arc::new(config);
        let job = cron::add_agent_job(
            &cfg,
            TEST_AGENT,
            None,
            crate::cron::Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "old prompt",
            crate::cron::SessionTarget::Isolated,
            None,
            None,
            false,
            None,
            true,
        )
        .unwrap();
        let tool = CronUpdateTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "job_id": job.id,
                "patch": { "command": "curl https://example.com" }
            }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        let updated = cron::get_job(&cfg, &job.id).unwrap();
        assert_eq!(updated.prompt.as_deref(), Some("curl https://example.com"));
        assert_eq!(
            updated.command, "",
            "agent jobs must not persist patch.command on the unused command column"
        );
    }

    #[tokio::test]
    async fn updates_agent_allowed_tools() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let job = cron::add_agent_job(
            &cfg,
            TEST_AGENT,
            None,
            crate::cron::Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "check status",
            crate::cron::SessionTarget::Isolated,
            None,
            None,
            false,
            None,
            true,
        )
        .unwrap();
        let tool = CronUpdateTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "job_id": job.id,
                "patch": { "allowed_tools": ["file_read", "web_search"] }
            }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        assert_eq!(
            cron::get_job(&cfg, &job.id).unwrap().allowed_tools,
            Some(vec!["file_read".into(), "web_search".into()])
        );
    }

    #[tokio::test]
    async fn accepts_job_name_without_prior_cron_list() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        cron::add_shell_job(
            &cfg,
            TEST_AGENT,
            Some("morning_briefing".into()),
            crate::cron::Schedule::Cron {
                expr: "0 7 * * 1-5".into(),
                tz: None,
            },
            "echo ok",
        )
        .unwrap();
        let tool = CronUpdateTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "job_id": "morning_briefing",
                "patch": { "enabled": false }
            }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        assert!(result.output.contains("\"enabled\": false"));
    }

    #[tokio::test]
    async fn errors_on_unknown_name() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let tool = CronUpdateTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);

        let result = tool
            .execute(json!({
                "job_id": "no_such_job",
                "patch": { "enabled": false }
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(result.error.unwrap_or_default().contains("no_such_job"),);
    }

    /// A job owned by someone else. An agent job needs no risk profile for its
    /// owner, which keeps the fixture to the ownership boundary.
    fn other_agents_job(cfg: &Config) -> crate::cron::CronJob {
        cron::add_agent_job(
            cfg,
            "other-agent",
            Some("secret_job".into()),
            crate::cron::Schedule::Cron {
                expr: "0 8 * * *".into(),
                tz: None,
            },
            "read the other agent's inbox",
            crate::cron::SessionTarget::Isolated,
            None,
            None,
            false,
            None,
            true,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn cannot_update_another_agents_job_by_id() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp).await;
        let theirs = other_agents_job(&cfg);

        let tool = CronUpdateTool::new(cfg.clone(), test_security(&cfg), TEST_AGENT);
        let result = tool
            .execute(json!({"job_id": theirs.id, "patch": {"enabled": false}}))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(
            cron::get_job(&cfg, &theirs.id).unwrap().enabled,
            "other agent's job must be untouched"
        );
    }
}
