pub use neuro_runtime::cron::*;

use crate::config::Config;
use anyhow::{Result, bail};
use neuro_runtime::i18n::{get_required_cli_string, get_required_cli_string_with_args};

/// Bail with a clear error if the named agent isn't configured.
fn require_configured_agent(config: &Config, agent_alias: &str) -> Result<()> {
    if config.agent(agent_alias).is_none() {
        ::neuro_log::record!(
            WARN,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Reject)
                .with_outcome(::neuro_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"agent_alias": agent_alias})),
            "cron CLI rejected: unknown agent alias"
        );
        anyhow::bail!("Unknown agent {agent_alias:?} (no [agents.{agent_alias}] entry configured)");
    }
    Ok(())
}

fn delivery_config_from_cli(
    channel: Option<String>,
    to: Option<String>,
) -> Result<Option<DeliveryConfig>> {
    match (channel, to) {
        (None, None) => Ok(None),
        (Some(channel), Some(to)) => {
            let delivery = DeliveryConfig {
                mode: "announce".to_string(),
                channel: Some(channel),
                to: Some(to),
                thread_id: None,
                best_effort: true,
            };
            validate_delivery_config(Some(&delivery))?;
            Ok(Some(delivery))
        }
        _ => bail!("--delivery-channel and --delivery-to must be specified together"),
    }
}

fn agent_allowed_tools_arg(
    no_tools: bool,
    allowed_tools: Vec<String>,
) -> Result<Option<Vec<String>>> {
    if no_tools {
        if !allowed_tools.is_empty() {
            bail!("--no-tools cannot be combined with --allowed-tool");
        }
        return Ok(Some(Vec::new()));
    }
    Ok(if allowed_tools.is_empty() {
        None
    } else {
        Some(allowed_tools)
    })
}

fn parse_explicit_rfc3339_utc(raw: &str) -> Result<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .map(|timestamp| timestamp.with_timezone(&chrono::Utc))
        .map_err(|err| {
            ::neuro_log::record!(
                WARN,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Reject)
                    .with_outcome(::neuro_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "raw": raw,
                        "error": format!("{}", err),
                    })),
                "cron --at rejected: timestamp lacks explicit Z/offset or is malformed"
            );
            anyhow::Error::msg(format!(
                "Invalid RFC3339 timestamp for --at: expected RFC3339 timestamp with explicit Z or offset, e.g. 2026-05-18T09:00:00Z or 2026-05-18T09:00:00-04:00; got '{raw}': {err}"
            ))
        })
}

pub fn handle_command(command: crate::CronCommands, config: &Config) -> Result<()> {
    match command {
        crate::CronCommands::List => {
            let jobs = list_jobs(config)?;
            if jobs.is_empty() {
                println!("{}", get_required_cli_string("cli-cron-none"));
                println!("\n{}", get_required_cli_string("cli-cron-usage"));
                println!("  neuro cron add '0 9 * * *' 'agent -m \"Good morning!\"'"); // i18n-exempt: literal command example
                return Ok(());
            }

            println!(
                "{}",
                get_required_cli_string_with_args(
                    "cli-cron-jobs-header",
                    &[("count", &jobs.len().to_string())]
                )
            );
            for job in jobs {
                let last_run = job
                    .last_run
                    .map_or_else(|| "never".into(), |d| d.to_rfc3339());
                let last_status = job.last_status.unwrap_or_else(|| "n/a".into());
                println!(
                    "- {} | {:?} | next={} | last={} ({})",
                    job.id,
                    job.schedule,
                    job.next_run.to_rfc3339(),
                    last_run,
                    last_status,
                );
                if !job.command.is_empty() {
                    println!(
                        "{}",
                        get_required_cli_string_with_args(
                            "cli-cron-list-cmd",
                            &[("cmd", &job.command)]
                        )
                    );
                }
                if let Some(prompt) = &job.prompt {
                    println!(
                        "{}",
                        get_required_cli_string_with_args(
                            "cli-cron-list-prompt",
                            &[("prompt", prompt)]
                        )
                    );
                }
            }
            Ok(())
        }
        crate::CronCommands::Add {
            expression,
            agent_alias,
            tz,
            prompt,
            allowed_tools,
            uses_memory,
            command,
        } => {
            require_configured_agent(config, &agent_alias)?;
            let schedule = Schedule::Cron {
                expr: expression,
                tz,
            };
            if prompt {
                let job = add_agent_job(
                    config,
                    &agent_alias,
                    None,
                    schedule,
                    &command,
                    SessionTarget::Isolated,
                    None,
                    None,
                    false,
                    if allowed_tools.is_empty() {
                        None
                    } else {
                        Some(allowed_tools)
                    },
                    uses_memory.unwrap_or(true),
                )?;
                println!(
                    "{}",
                    get_required_cli_string_with_args("cli-cron-added-agent", &[("id", &job.id)])
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args("cli-cron-expr", &[("v", &job.expression)])
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-next",
                        &[("v", &job.next_run.to_rfc3339())]
                    )
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-prompt",
                        &[("v", job.prompt.as_deref().unwrap_or_default())]
                    )
                );
            } else {
                if !allowed_tools.is_empty() {
                    bail!("--allowed-tool is only supported with --prompt cron jobs");
                }
                let job = add_shell_job(config, &agent_alias, None, schedule, &command)?;
                println!(
                    "{}",
                    get_required_cli_string_with_args("cli-cron-added", &[("id", &job.id)])
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args("cli-cron-expr2", &[("v", &job.expression)])
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-next2",
                        &[("v", &job.next_run.to_rfc3339())]
                    )
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args("cli-cron-cmd", &[("v", &job.command)])
                );
            }
            Ok(())
        }
        crate::CronCommands::AddAt {
            at,
            agent_alias,
            prompt,
            allowed_tools,
            uses_memory,
            command,
        } => {
            require_configured_agent(config, &agent_alias)?;
            let at = parse_explicit_rfc3339_utc(&at)?;
            let schedule = Schedule::At { at };
            if prompt {
                let job = add_agent_job(
                    config,
                    &agent_alias,
                    None,
                    schedule,
                    &command,
                    SessionTarget::Isolated,
                    None,
                    None,
                    true,
                    if allowed_tools.is_empty() {
                        None
                    } else {
                        Some(allowed_tools)
                    },
                    uses_memory.unwrap_or(true),
                )?;
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-added-oneshot-agent",
                        &[("id", &job.id)]
                    )
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-at",
                        &[("v", &job.next_run.to_rfc3339())]
                    )
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-prompt",
                        &[("v", job.prompt.as_deref().unwrap_or_default())]
                    )
                );
            } else {
                if !allowed_tools.is_empty() {
                    bail!("--allowed-tool is only supported with --prompt cron jobs");
                }
                let job = add_shell_job(config, &agent_alias, None, schedule, &command)?;
                println!(
                    "{}",
                    get_required_cli_string_with_args("cli-cron-added-oneshot", &[("id", &job.id)])
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-at2",
                        &[("v", &job.next_run.to_rfc3339())]
                    )
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args("cli-cron-cmd", &[("v", &job.command)])
                );
            }
            Ok(())
        }
        crate::CronCommands::AddEvery {
            every_ms,
            agent_alias,
            prompt,
            allowed_tools,
            uses_memory,
            command,
        } => {
            require_configured_agent(config, &agent_alias)?;
            let schedule = Schedule::Every { every_ms };
            if prompt {
                let job = add_agent_job(
                    config,
                    &agent_alias,
                    None,
                    schedule,
                    &command,
                    SessionTarget::Isolated,
                    None,
                    None,
                    false,
                    if allowed_tools.is_empty() {
                        None
                    } else {
                        Some(allowed_tools)
                    },
                    uses_memory.unwrap_or(true),
                )?;
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-added-interval-agent",
                        &[("id", &job.id)]
                    )
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-every",
                        &[("v", &every_ms.to_string())]
                    )
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-next3",
                        &[("v", &job.next_run.to_rfc3339())]
                    )
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-prompt3",
                        &[("v", job.prompt.as_deref().unwrap_or_default())]
                    )
                );
            } else {
                if !allowed_tools.is_empty() {
                    bail!("--allowed-tool is only supported with --prompt cron jobs");
                }
                let job = add_shell_job(config, &agent_alias, None, schedule, &command)?;
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-added-interval",
                        &[("id", &job.id)]
                    )
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-every",
                        &[("v", &every_ms.to_string())]
                    )
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-next3",
                        &[("v", &job.next_run.to_rfc3339())]
                    )
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args("cli-cron-cmd3", &[("v", &job.command)])
                );
            }
            Ok(())
        }
        crate::CronCommands::AfterRestart {
            delay,
            agent_alias,
            prompt,
            allowed_tools,
            no_tools,
            name,
            delivery_channel,
            delivery_to,
            command,
        } => {
            require_configured_agent(config, &agent_alias)?;
            let duration = parse_delay(&delay)?;
            let after_seconds = u64::try_from(duration.num_seconds()).map_err(|_| {
                ::neuro_log::record!(
                    ERROR,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Reject)
                        .with_outcome(::neuro_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"delay": delay})),
                    "cron after-restart delay is too large"
                );
                anyhow::Error::msg("delay duration is too large")
            })?;
            if after_seconds == 0 {
                bail!("delay must be greater than zero");
            }
            let schedule = Schedule::AfterRestart { after_seconds };
            let delivery = delivery_config_from_cli(delivery_channel, delivery_to)?;
            if !prompt && !allowed_tools.is_empty() {
                bail!("--allowed-tool is only supported with --prompt cron jobs");
            }
            let allowed_tools = agent_allowed_tools_arg(no_tools, allowed_tools)?;
            if prompt {
                // Keep the row across restarts (once-per-cold-start, not once-ever).
                let job = add_agent_job(
                    config,
                    &agent_alias,
                    name,
                    schedule,
                    &command,
                    SessionTarget::Isolated,
                    None,
                    delivery,
                    false,
                    allowed_tools,
                    true,
                )?;
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-added-oneshot-agent",
                        &[("id", &job.id)]
                    )
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-at",
                        &[("v", &job.next_run.to_rfc3339())]
                    )
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-prompt",
                        &[("v", job.prompt.as_deref().unwrap_or_default())]
                    )
                );
            } else {
                let job = add_shell_job_with_approval(
                    config,
                    &agent_alias,
                    name,
                    schedule,
                    &command,
                    delivery,
                    true,
                )?;
                println!(
                    "{}",
                    get_required_cli_string_with_args("cli-cron-added-oneshot", &[("id", &job.id)])
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-at2",
                        &[("v", &job.next_run.to_rfc3339())]
                    )
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args("cli-cron-cmd", &[("v", &job.command)])
                );
            }
            Ok(())
        }
        crate::CronCommands::Once {
            delay,
            agent_alias,
            prompt,
            allowed_tools,
            no_tools,
            name,
            delivery_channel,
            delivery_to,
            uses_memory,
            command,
        } => {
            require_configured_agent(config, &agent_alias)?;
            if prompt {
                let duration = parse_delay(&delay)?;
                let at = chrono::Utc::now() + duration;
                let schedule = Schedule::At { at };
                let delivery = delivery_config_from_cli(delivery_channel, delivery_to)?;
                let allowed_tools = agent_allowed_tools_arg(no_tools, allowed_tools)?;
                let job = add_agent_job(
                    config,
                    &agent_alias,
                    name,
                    schedule,
                    &command,
                    SessionTarget::Isolated,
                    None,
                    delivery,
                    true,
                    allowed_tools,
                    uses_memory.unwrap_or(true),
                )?;
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-added-oneshot-agent",
                        &[("id", &job.id)]
                    )
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-at",
                        &[("v", &job.next_run.to_rfc3339())]
                    )
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-prompt",
                        &[("v", job.prompt.as_deref().unwrap_or_default())]
                    )
                );
            } else {
                if !allowed_tools.is_empty() {
                    bail!("--allowed-tool is only supported with --prompt cron jobs");
                }
                let job = add_once(config, &agent_alias, &delay, &command)?;
                println!(
                    "{}",
                    get_required_cli_string_with_args("cli-cron-added-oneshot", &[("id", &job.id)])
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-cron-at2",
                        &[("v", &job.next_run.to_rfc3339())]
                    )
                );
                println!(
                    "{}",
                    get_required_cli_string_with_args("cli-cron-cmd", &[("v", &job.command)])
                );
            }
            Ok(())
        }
        crate::CronCommands::Update {
            id,
            agent_alias,
            expression,
            tz,
            command,
            name,
            allowed_tools,
            uses_memory,
        } => {
            require_configured_agent(config, &agent_alias)?;
            if expression.is_none()
                && tz.is_none()
                && command.is_none()
                && name.is_none()
                && allowed_tools.is_empty()
                && uses_memory.is_none()
            {
                bail!("{}", get_required_cli_string("cli-cron-update-no-field"));
            }

            let existing = if expression.is_some() || tz.is_some() || !allowed_tools.is_empty() {
                Some(get_job(config, &id)?)
            } else {
                None
            };

            // Merge expression/tz with the existing schedule so that
            // --tz alone updates the timezone and --expression alone
            // preserves the existing timezone.
            let schedule = if expression.is_some() || tz.is_some() {
                let existing = existing
                    .as_ref()
                    .expect("existing job must be loaded when updating schedule");
                let (existing_expr, existing_tz) = match &existing.schedule {
                    Schedule::Cron {
                        expr,
                        tz: existing_tz,
                    } => (expr.clone(), existing_tz.clone()),
                    _ => bail!("Cannot update expression/tz on a non-cron schedule"),
                };
                Some(Schedule::Cron {
                    expr: expression.unwrap_or(existing_expr),
                    tz: tz.or(existing_tz),
                })
            } else {
                None
            };

            if !allowed_tools.is_empty() {
                let existing = existing
                    .as_ref()
                    .expect("existing job must be loaded when updating allowed tools");
                if existing.job_type != JobType::Agent {
                    bail!("--allowed-tool is only supported for agent cron jobs");
                }
            }

            let patch = CronJobPatch {
                schedule,
                command,
                name,
                allowed_tools: if allowed_tools.is_empty() {
                    None
                } else {
                    Some(allowed_tools)
                },
                uses_memory,
                ..CronJobPatch::default()
            };

            let job = update_shell_job_with_approval(config, &agent_alias, &id, patch, false)?;
            println!(
                "{}",
                get_required_cli_string_with_args("cli-cron-updated", &[("id", &job.id)])
            );
            println!(
                "{}",
                get_required_cli_string_with_args("cli-cron-expr2", &[("v", &job.expression)])
            );
            println!(
                "{}",
                get_required_cli_string_with_args(
                    "cli-cron-next2",
                    &[("v", &job.next_run.to_rfc3339())]
                )
            );
            println!(
                "{}",
                get_required_cli_string_with_args("cli-cron-cmd", &[("v", &job.command)])
            );
            Ok(())
        }
        crate::CronCommands::Remove { id } => {
            remove_job(config, &id)?;
            println!(
                "{}",
                get_required_cli_string_with_args("cli-cron-removed", &[("id", &id)])
            );
            Ok(())
        }
        crate::CronCommands::Pause { id } => {
            pause_job(config, &id)?;
            println!(
                "{}",
                get_required_cli_string_with_args("cli-cron-paused", &[("id", &id)])
            );
            Ok(())
        }
        crate::CronCommands::Resume { id } => {
            resume_job(config, &id)?;
            println!(
                "{}",
                get_required_cli_string_with_args("cli-cron-resumed", &[("id", &id)])
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn test_config(tmp: &TempDir) -> Config {
        let mut config = Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        config
            .risk_profiles
            .entry("test-agent".to_string())
            .or_default();
        config
            .runtime_profiles
            .entry("test-agent".to_string())
            .or_default();
        config
            .providers
            .models
            .ensure("openrouter", "test-agent")
            .expect("known family");
        config.agents.entry("test-agent".to_string()).or_insert(
            neuro_config::schema::AliasedAgentConfig {
                model_provider: "openrouter.test-agent".into(),
                risk_profile: "test-agent".into(),
                runtime_profile: "test-agent".into(),
                ..Default::default()
            },
        );
        config
    }

    #[test]
    fn cli_add_at_rejects_timestamp_without_explicit_offset_with_actionable_error() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let result = handle_command(
            crate::CronCommands::AddAt {
                at: "2026-05-18T09:00:00".into(),
                agent_alias: "test-agent".into(),
                prompt: false,
                allowed_tools: vec![],
                uses_memory: None,
                command: "echo at".into(),
            },
            &config,
        );

        let error = result.expect_err("bare local timestamp must be rejected");
        let message = error.to_string();
        assert!(
            message.contains("RFC3339 timestamp with explicit Z or offset"),
            "error should explain the explicit offset requirement: {message}"
        );
        assert!(message.contains("2026-05-18T09:00:00Z"));
        assert!(message.contains("2026-05-18T09:00:00-04:00"));
    }

    // --- CLI handler coverage: `handle_command` merge/validation logic ---
    // The runtime crate tests the underlying `add_*`/`update_*` APIs; these
    // tests cover the root-crate CLI wrapper that merges flags into a patch.

    #[test]
    fn cli_add_prompt_creates_agent_job() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        handle_command(
            crate::CronCommands::Add {
                expression: "*/15 * * * *".into(),
                agent_alias: "test-agent".into(),
                tz: None,
                prompt: true,
                allowed_tools: vec![],
                uses_memory: None,
                command: "Check server health".into(),
            },
            &config,
        )
        .unwrap();

        let jobs = list_jobs(&config).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].job_type, JobType::Agent);
        assert_eq!(jobs[0].prompt.as_deref(), Some("Check server health"));
    }

    #[test]
    fn cli_add_without_prompt_creates_shell_job() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        handle_command(
            crate::CronCommands::Add {
                expression: "*/5 * * * *".into(),
                agent_alias: "test-agent".into(),
                tz: None,
                prompt: false,
                allowed_tools: vec![],
                uses_memory: None,
                command: "echo ok".into(),
            },
            &config,
        )
        .unwrap();

        let jobs = list_jobs(&config).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].job_type, JobType::Shell);
        assert_eq!(jobs[0].command, "echo ok");
    }

    #[test]
    fn cli_add_rejects_allowed_tools_without_prompt() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let result = handle_command(
            crate::CronCommands::Add {
                expression: "*/5 * * * *".into(),
                agent_alias: "test-agent".into(),
                tz: None,
                prompt: false,
                allowed_tools: vec!["shell".into()],
                uses_memory: None,
                command: "echo ok".into(),
            },
            &config,
        );

        let message = result
            .expect_err("shell job must reject --allowed-tool")
            .to_string();
        assert!(message.contains("--allowed-tool is only supported with --prompt"));
    }

    fn make_cli_job(config: &Config, expr: &str, tz: Option<&str>) -> CronJob {
        add_shell_job(
            config,
            "test-agent",
            None,
            Schedule::Cron {
                expr: expr.into(),
                tz: tz.map(Into::into),
            },
            "echo ok",
        )
        .unwrap()
    }

    fn cli_update(
        config: &Config,
        id: &str,
        expression: Option<&str>,
        tz: Option<&str>,
        command: Option<&str>,
        name: Option<&str>,
        allowed_tools: Vec<String>,
    ) -> Result<()> {
        handle_command(
            crate::CronCommands::Update {
                id: id.into(),
                agent_alias: "test-agent".into(),
                expression: expression.map(Into::into),
                tz: tz.map(Into::into),
                command: command.map(Into::into),
                name: name.map(Into::into),
                allowed_tools,
                uses_memory: None,
            },
            config,
        )
    }

    #[test]
    fn cli_update_expression_alone_preserves_existing_tz() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = make_cli_job(&config, "*/5 * * * *", Some("America/New_York"));

        cli_update(
            &config,
            &job.id,
            Some("*/10 * * * *"),
            None,
            None,
            None,
            vec![],
        )
        .unwrap();

        let updated = get_job(&config, &job.id).unwrap();
        match updated.schedule {
            Schedule::Cron { expr, tz } => {
                assert_eq!(expr, "*/10 * * * *");
                assert_eq!(tz.as_deref(), Some("America/New_York"));
            }
            other => panic!("expected cron schedule, got {other:?}"),
        }
    }

    #[test]
    fn cli_update_tz_alone_preserves_existing_expression() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = make_cli_job(&config, "*/5 * * * *", Some("America/New_York"));

        cli_update(
            &config,
            &job.id,
            None,
            Some("Europe/Berlin"),
            None,
            None,
            vec![],
        )
        .unwrap();

        let updated = get_job(&config, &job.id).unwrap();
        match updated.schedule {
            Schedule::Cron { expr, tz } => {
                assert_eq!(expr, "*/5 * * * *");
                assert_eq!(tz.as_deref(), Some("Europe/Berlin"));
            }
            other => panic!("expected cron schedule, got {other:?}"),
        }
    }

    #[test]
    fn cli_update_no_flags_fails() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = make_cli_job(&config, "*/5 * * * *", None);

        let result = cli_update(&config, &job.id, None, None, None, None, vec![]);

        let message = result.expect_err("no-op update must fail").to_string();
        assert!(message.contains("At least one of --expression"));
    }

    #[test]
    fn cli_update_rejects_allowed_tools_on_shell_job() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = make_cli_job(&config, "*/5 * * * *", None);

        let result = cli_update(
            &config,
            &job.id,
            None,
            None,
            None,
            None,
            vec!["shell".into()],
        );

        let message = result
            .expect_err("shell job must reject --allowed-tool")
            .to_string();
        assert!(message.contains("--allowed-tool is only supported for agent cron jobs"));
    }

    #[test]
    fn cli_update_allowed_tools_persist_on_agent_job() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_agent_job(
            &config,
            "test-agent",
            None,
            Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "original prompt",
            SessionTarget::Isolated,
            None,
            None,
            false,
            None,
            true,
        )
        .unwrap();

        cli_update(
            &config,
            &job.id,
            None,
            None,
            None,
            None,
            vec!["shell".into()],
        )
        .unwrap();

        let updated = get_job(&config, &job.id).unwrap();
        assert_eq!(updated.allowed_tools, Some(vec!["shell".into()]));
    }

    #[test]
    fn cli_add_rejects_unknown_agent_alias() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let result = handle_command(
            crate::CronCommands::Add {
                expression: "*/5 * * * *".into(),
                agent_alias: "ghost".into(),
                tz: None,
                prompt: false,
                allowed_tools: vec![],
                uses_memory: None,
                command: "echo ok".into(),
            },
            &config,
        );

        let message = result
            .expect_err("unknown agent must be rejected")
            .to_string();
        assert!(message.contains("Unknown agent"));
        assert!(list_jobs(&config).unwrap().is_empty());
    }
}
