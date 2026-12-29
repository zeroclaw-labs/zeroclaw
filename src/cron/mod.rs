pub use zeroclaw_runtime::cron::*;

use crate::config::Config;
use anyhow::{Result, bail};
use zeroclaw_runtime::i18n::{get_required_cli_string, get_required_cli_string_with_args};

/// Bail with a clear error if the named agent isn't configured.
fn require_configured_agent(config: &Config, agent_alias: &str) -> Result<()> {
    if config.agent(agent_alias).is_none() {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"agent_alias": agent_alias})),
            "cron CLI rejected: unknown agent alias"
        );
        anyhow::bail!("Unknown agent {agent_alias:?} (no [agents.{agent_alias}] entry configured)");
    }
    Ok(())
}

fn parse_explicit_rfc3339_utc(raw: &str) -> Result<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .map(|timestamp| timestamp.with_timezone(&chrono::Utc))
        .map_err(|err| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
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

/// Build a `DeliveryConfig` for a newly created job from the shared CLI flags.
///
/// Returns `None` (leaving the job's delivery mode `"none"`) when no delivery
/// flag is set, so omitting the flags keeps the pre-existing behaviour. Any flag
/// present builds an `"announce"` config, which `validate_delivery_config` (called
/// by the create paths) then checks for a channel and recipient. That includes
/// `--no-best-effort` on its own: it is a delivery request with no destination,
/// so it is rejected rather than silently dropped.
fn build_delivery(args: &crate::CronDeliveryArgs) -> Option<DeliveryConfig> {
    if !args.any_set() {
        return None;
    }
    Some(DeliveryConfig {
        mode: "announce".to_string(),
        channel: args.delivery_channel.clone(),
        to: args.delivery_to.clone(),
        thread_id: args.delivery_thread.clone(),
        best_effort: args.best_effort_override().unwrap_or(true),
        unfurl_links: None,
        unfurl_media: None,
    })
}

/// Apply the delivery flags as a patch over a job's stored delivery config.
///
/// `cron update` documents that only the fields you name change, so the delivery
/// flags follow that contract: an omitted field keeps its stored value. Changing
/// a channel therefore no longer clears an existing thread id or resets the
/// best-effort policy, and `--to` or `--thread` alone can amend a destination
/// without restating it.
///
/// Only a job already in `"announce"` mode has fields worth preserving. When
/// delivery was off, a stale channel or recipient left in the stored row must not
/// be resurrected by an unrelated flag, so the merge starts from an empty config
/// and the caller has to name a destination.
fn merge_delivery(
    existing: &DeliveryConfig,
    args: &crate::CronDeliveryArgs,
) -> Option<DeliveryConfig> {
    if !args.any_set() {
        return None;
    }
    let base = if existing.mode.eq_ignore_ascii_case("announce") {
        existing.clone()
    } else {
        DeliveryConfig::default()
    };
    Some(DeliveryConfig {
        mode: "announce".to_string(),
        channel: args.delivery_channel.clone().or(base.channel),
        to: args.delivery_to.clone().or(base.to),
        thread_id: args.delivery_thread.clone().or(base.thread_id),
        best_effort: args.best_effort_override().unwrap_or(base.best_effort),
        unfurl_links: base.unfurl_links,
        unfurl_media: base.unfurl_media,
    })
}

/// Confirm the payload the scheduler will actually run after `cron update`.
///
/// Agent jobs store that payload in `prompt` (including `--command` remaps),
/// while shell jobs keep it in `command`. Printing the unused column after a
/// successful remap makes the confirmation contradict the stored change.
fn cron_update_payload_confirmation(
    job_type: &JobType,
    command: &str,
    prompt: Option<&str>,
) -> String {
    match job_type {
        JobType::Agent => get_required_cli_string_with_args(
            "cli-cron-prompt",
            &[("v", prompt.unwrap_or_default())],
        ),
        JobType::Shell => get_required_cli_string_with_args("cli-cron-cmd", &[("v", command)]),
    }
}

/// Render terminal control characters as harmless visible text (e.g. `\r`,
/// `\u{1b}`) so retained output from shell jobs cannot move the cursor, erase
/// rows, or inject ANSI styling into the operator's terminal. Unicode bidi
/// formatters (U+202A..=U+202E, U+2066..=U+2069) are escaped too, so retained
/// output cannot reorder the surrounding terminal text. Printable text,
/// including backslashes, passes through unchanged.
fn escape_terminal_controls(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch.is_control()
            || ('\u{202a}'..='\u{202e}').contains(&ch)
            || ('\u{2066}'..='\u{2069}').contains(&ch)
        {
            out.extend(ch.escape_debug());
        } else {
            out.push(ch);
        }
    }
    out
}

/// First line of a run's output, with terminal controls escaped, capped at 80
/// chars, with a marker when the preview had to drop output. Blank output
/// renders as `n/a`, matching a missing output. Line structure is decided on
/// the raw output before escaping, so a control character can never merge or
/// split preview lines.
fn output_preview(output: &str) -> String {
    const PREVIEW_MAX_CHARS: usize = 80;
    let first_line = output.lines().next().unwrap_or("");
    if first_line.trim().is_empty() {
        return "n/a".into();
    }
    let escaped = escape_terminal_controls(first_line);
    let truncated = escaped.chars().count() > PREVIEW_MAX_CHARS || output.lines().nth(1).is_some();
    let preview: String = escaped.chars().take(PREVIEW_MAX_CHARS).collect();
    if truncated {
        format!("{preview}…")
    } else {
        preview
    }
}

/// Render one `cron runs` row: UTC start, job id, status, duration, and a
/// one-line output preview. Data-only line, matching `cron list` row style.
fn format_run_line(run: &CronRun) -> String {
    let duration = run
        .duration_ms
        .map(|ms| ms.to_string())
        .unwrap_or_else(|| "n/a".into());
    let preview = run
        .output
        .as_deref()
        .map(output_preview)
        .unwrap_or_else(|| "n/a".into());
    format!(
        "- {} | {} | {} | {}ms | {}",
        run.started_at.to_rfc3339(),
        run.job_id,
        run.status,
        duration,
        preview,
    )
}

/// Print where a created/updated job's output will go, so an `ok` job status is
/// never mistaken for a successful delivery.
fn print_delivery_line(job: &CronJob) {
    let value = if job.delivery.mode.eq_ignore_ascii_case("announce") {
        match (job.delivery.channel.as_deref(), job.delivery.to.as_deref()) {
            (Some(channel), Some(to)) => format!("{channel} \u{2192} {to}"),
            (Some(channel), None) => channel.to_string(),
            _ => "announce".to_string(),
        }
    } else {
        get_required_cli_string("cli-cron-delivery-disabled")
    };
    println!(
        "{}",
        get_required_cli_string_with_args("cli-cron-delivery", &[("v", &value)])
    );
}

/// Build the `cron runs` output lines: a localized header followed by one
/// data row per run, or the localized "none" message when history is empty
/// (no header then — the count would read as zero total runs). Kept apart
/// from printing so the row selection and messaging stay directly testable.
fn cron_runs_lines(config: &Config, job: Option<&str>, limit: u64) -> Result<Vec<String>> {
    let limit = usize::try_from(limit).unwrap_or(10);
    let runs = match job {
        Some(job_id) => list_runs(config, job_id, limit)?,
        None => list_recent_runs(config, limit)?,
    };
    if runs.is_empty() {
        // With a job filter, empty history is ambiguous: the id may name no
        // job at all. Resolving the job turns that case into the same
        // "not found" error `get_job` already defines, while a real job that
        // simply has not run yet still prints the "none" message.
        if let Some(job_id) = job {
            get_job(config, job_id)?;
        }
        return Ok(vec![get_required_cli_string("cli-cron-runs-none")]);
    }
    let mut lines = Vec::with_capacity(runs.len() + 1);
    lines.push(get_required_cli_string_with_args(
        "cli-cron-runs-header",
        &[("count", &runs.len().to_string())],
    ));
    lines.extend(runs.iter().map(format_run_line));
    Ok(lines)
}

pub fn handle_command(command: crate::CronCommands, config: &Config) -> Result<()> {
    match command {
        crate::CronCommands::List => {
            let jobs = list_jobs(config)?;
            if jobs.is_empty() {
                println!("{}", get_required_cli_string("cli-cron-none"));
                println!("\n{}", get_required_cli_string("cli-cron-usage"));
                println!("  zeroclaw cron add '0 9 * * *' 'echo ok' --agent sentinel"); // i18n-exempt: literal command example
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
        crate::CronCommands::Runs { job, limit } => {
            for line in cron_runs_lines(config, job.as_deref(), limit)? {
                println!("{line}");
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
            delivery,
            command,
        } => {
            require_configured_agent(config, &agent_alias)?;
            let schedule = Schedule::Cron {
                expr: expression,
                tz,
            };
            let delivery = build_delivery(&delivery);
            if prompt {
                let job = add_agent_job(
                    config,
                    &agent_alias,
                    None,
                    schedule,
                    &command,
                    SessionTarget::Isolated,
                    None,
                    delivery,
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
                print_delivery_line(&job);
            } else {
                if !allowed_tools.is_empty() {
                    bail!("--allowed-tool is only supported with --prompt cron jobs");
                }
                let job = add_shell_job_with_approval(
                    config,
                    &agent_alias,
                    None,
                    schedule,
                    &command,
                    delivery,
                    false,
                )?;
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
                print_delivery_line(&job);
            }
            Ok(())
        }
        crate::CronCommands::AddAt {
            at,
            agent_alias,
            prompt,
            allowed_tools,
            uses_memory,
            delivery,
            command,
        } => {
            require_configured_agent(config, &agent_alias)?;
            let at = parse_explicit_rfc3339_utc(&at)?;
            let schedule = Schedule::At { at };
            let delivery = build_delivery(&delivery);
            if prompt {
                let job = add_agent_job(
                    config,
                    &agent_alias,
                    None,
                    schedule,
                    &command,
                    SessionTarget::Isolated,
                    None,
                    delivery,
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
                print_delivery_line(&job);
            } else {
                if !allowed_tools.is_empty() {
                    bail!("--allowed-tool is only supported with --prompt cron jobs");
                }
                let job = add_shell_job_with_approval(
                    config,
                    &agent_alias,
                    None,
                    schedule,
                    &command,
                    delivery,
                    false,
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
                print_delivery_line(&job);
            }
            Ok(())
        }
        crate::CronCommands::AddEvery {
            every_ms,
            agent_alias,
            prompt,
            allowed_tools,
            uses_memory,
            delivery,
            command,
        } => {
            require_configured_agent(config, &agent_alias)?;
            let schedule = Schedule::Every { every_ms };
            let delivery = build_delivery(&delivery);
            if prompt {
                let job = add_agent_job(
                    config,
                    &agent_alias,
                    None,
                    schedule,
                    &command,
                    SessionTarget::Isolated,
                    None,
                    delivery,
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
                print_delivery_line(&job);
            } else {
                if !allowed_tools.is_empty() {
                    bail!("--allowed-tool is only supported with --prompt cron jobs");
                }
                let job = add_shell_job_with_approval(
                    config,
                    &agent_alias,
                    None,
                    schedule,
                    &command,
                    delivery,
                    false,
                )?;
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
                print_delivery_line(&job);
            }
            Ok(())
        }
        crate::CronCommands::Once {
            delay,
            agent_alias,
            prompt,
            allowed_tools,
            uses_memory,
            delivery,
            command,
        } => {
            require_configured_agent(config, &agent_alias)?;
            let delivery = build_delivery(&delivery);
            if prompt {
                let duration = parse_delay(&delay)?;
                let Some(at) = chrono::Utc::now().checked_add_signed(duration) else {
                    bail!("delay '{}' is too large", delay.trim());
                };
                let schedule = Schedule::At { at };
                let job = add_agent_job(
                    config,
                    &agent_alias,
                    None,
                    schedule,
                    &command,
                    SessionTarget::Isolated,
                    None,
                    delivery,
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
                print_delivery_line(&job);
            } else {
                if !allowed_tools.is_empty() {
                    bail!("--allowed-tool is only supported with --prompt cron jobs");
                }
                let job = add_once(config, &agent_alias, &delay, &command, delivery)?;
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
                print_delivery_line(&job);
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
            delivery,
        } => {
            require_configured_agent(config, &agent_alias)?;
            let delivery_requested = delivery.any_set();

            let existing = if expression.is_some()
                || tz.is_some()
                || !allowed_tools.is_empty()
                || delivery_requested
            {
                Some(get_job(config, &id)?)
            } else {
                None
            };

            // Delivery flags are a patch over the stored config, matching this
            // command's contract that only the fields you name change. The
            // create paths validate inside `add_*_with_approval`; the update
            // path does not, so validate the merged result here.
            let delivery = if delivery_requested {
                let existing = existing
                    .as_ref()
                    .expect("existing job must be loaded when updating delivery");
                let merged = merge_delivery(&existing.delivery, &delivery);
                validate_delivery_config(merged.as_ref())?;
                merged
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
                delivery,
                ..CronJobPatch::default()
            };

            // `--agent` is the operator's reassignment: it becomes the job's
            // owner. Naming the current owner leaves ownership untouched, so
            // same-owner edits of declarative jobs still work.
            let job = update_shell_job_with_approval_reassigning(
                config,
                &agent_alias,
                &id,
                patch,
                false,
            )?;
            println!(
                "{}",
                get_required_cli_string_with_args("cli-cron-updated", &[("id", &job.id)])
            );
            println!(
                "{}",
                get_required_cli_string_with_args("cli-cron-agent", &[("v", &job.agent_alias)])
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
                cron_update_payload_confirmation(
                    &job.job_type,
                    &job.command,
                    job.prompt.as_deref()
                )
            );
            print_delivery_line(&job);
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
            zeroclaw_config::schema::AliasedAgentConfig {
                model_provider: "openrouter.test-agent".into(),
                risk_profile: "test-agent".into(),
                runtime_profile: "test-agent".into(),
                ..Default::default()
            },
        );
        config
    }

    fn add_second_agent(config: &mut Config, alias: &str) {
        config.agents.insert(
            alias.to_string(),
            zeroclaw_config::schema::AliasedAgentConfig {
                model_provider: "openrouter.test-agent".into(),
                risk_profile: "test-agent".into(),
                runtime_profile: "test-agent".into(),
                ..Default::default()
            },
        );
    }

    fn cli_update(id: &str, agent: &str, name: Option<&str>) -> crate::CronCommands {
        crate::CronCommands::Update {
            id: id.to_string(),
            agent_alias: agent.to_string(),
            expression: None,
            tz: None,
            command: None,
            name: name.map(str::to_string),
            allowed_tools: vec![],
            uses_memory: None,
            delivery: crate::CronDeliveryArgs::default(),
        }
    }

    /// Seed a declarative shell job owned by `test-agent` through the real
    /// config sync path.
    fn seed_declarative_job(config: &mut Config, id: &str) {
        config
            .agents
            .get_mut("test-agent")
            .unwrap()
            .cron_jobs
            .push(id.to_string());
        let decls = std::collections::HashMap::from([(
            id.to_string(),
            zeroclaw_config::schema::CronJobDecl {
                name: Some("decl".into()),
                job_type: "shell".into(),
                schedule: zeroclaw_config::schema::CronScheduleDecl::Cron {
                    expr: "0 2 * * *".into(),
                    tz: None,
                },
                command: Some("echo backup".into()),
                ..Default::default()
            },
        )]);
        sync_declarative_jobs(config, &decls).unwrap();
        assert_eq!(get_job(config, id).unwrap().source, "declarative");
    }

    #[test]
    fn cli_update_agent_reassigns_imperative_job() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        add_second_agent(&mut config, "secretary");
        let job = add_job(&config, "test-agent", "*/5 * * * *", "echo ok").unwrap();

        handle_command(cli_update(&job.id, "secretary", None), &config).unwrap();
        assert_eq!(get_job(&config, &job.id).unwrap().agent_alias, "secretary");
    }

    #[test]
    fn cli_update_same_owner_edits_declarative_job() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_declarative_job(&mut config, "nightly-backup");

        handle_command(
            cli_update("nightly-backup", "test-agent", Some("renamed")),
            &config,
        )
        .unwrap();
        let stored = get_job(&config, "nightly-backup").unwrap();
        assert_eq!(stored.agent_alias, "test-agent");
        assert_eq!(stored.name.as_deref(), Some("renamed"));
    }

    #[test]
    fn cli_update_rejects_declarative_owner_transfer() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        seed_declarative_job(&mut config, "nightly-backup");
        add_second_agent(&mut config, "secretary");

        let err = handle_command(
            cli_update("nightly-backup", "secretary", Some("renamed")),
            &config,
        )
        .expect_err("declarative owner is config-owned");
        assert!(err.to_string().contains("cron_jobs"), "{err}");
        let stored = get_job(&config, "nightly-backup").unwrap();
        assert_eq!(stored.agent_alias, "test-agent");
        assert_eq!(stored.name.as_deref(), Some("decl"));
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
                delivery: crate::CronDeliveryArgs::default(),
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

    #[test]
    fn cli_delivery_update_keeps_the_jobs_unfurl_choice() {
        let existing = DeliveryConfig {
            mode: "announce".to_string(),
            channel: Some("slack.default".to_string()),
            to: Some("U123".to_string()),
            thread_id: None,
            best_effort: true,
            unfurl_links: Some(false),
            unfurl_media: Some(true),
        };
        let args = crate::CronDeliveryArgs {
            delivery_to: Some("U456".to_string()),
            ..crate::CronDeliveryArgs::default()
        };

        let merged = merge_delivery(&existing, &args).expect("a delivery flag was set");

        assert_eq!(merged.to.as_deref(), Some("U456"));
        assert_eq!(merged.unfurl_links, Some(false));
        assert_eq!(merged.unfurl_media, Some(true));
    }

    #[test]
    fn cli_once_prompt_with_a_delay_past_the_calendar_is_an_error() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        // 100,000,000 days parses, but now + 273,785 years is past chrono's
        // last representable date.
        let error = handle_command(
            crate::CronCommands::Once {
                delay: "100000000d".into(),
                agent_alias: "test-agent".into(),
                prompt: true,
                allowed_tools: vec![],
                uses_memory: None,
                delivery: crate::CronDeliveryArgs::default(),
                command: "say hi".into(),
            },
            &config,
        )
        .expect_err("a fire time past the calendar must be rejected");
        assert!(
            error.to_string().contains("too large"),
            "unexpected error {error}"
        );
        assert!(list_jobs(&config).unwrap().is_empty());
    }

    #[test]
    fn cli_once_with_a_fire_time_the_store_could_not_read_back_is_an_error() {
        use chrono::TimeZone;

        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        // The store's RFC 3339 text reads back up to the end of year 9999.
        // Whole days rounded up land on 1 or 2 January 10000.
        let first_unreadable = chrono::Utc.with_ymd_and_hms(10000, 1, 1, 0, 0, 0).unwrap();
        let days = (first_unreadable - chrono::Utc::now()).num_days() + 1;

        for prompt in [true, false] {
            let error = handle_command(
                crate::CronCommands::Once {
                    delay: format!("{days}d"),
                    agent_alias: "test-agent".into(),
                    prompt,
                    allowed_tools: vec![],
                    uses_memory: None,
                    delivery: crate::CronDeliveryArgs::default(),
                    command: "echo hi".into(),
                },
                &config,
            )
            .expect_err("a fire time the store cannot read back must be rejected");
            assert!(
                error.to_string().contains("too large"),
                "prompt={prompt}: unexpected error {error}"
            );
        }
        assert!(list_jobs(&config).unwrap().is_empty());
    }

    #[test]
    fn cli_add_persists_delivery_config() {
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
                delivery: crate::CronDeliveryArgs {
                    delivery_channel: Some("telegram".into()),
                    delivery_to: Some("12345".into()),
                    delivery_thread: None,
                    no_best_effort: true,
                    best_effort: false,
                },
                command: "echo ok".into(),
            },
            &config,
        )
        .unwrap();

        let jobs = list_jobs(&config).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].delivery.mode, "announce");
        assert_eq!(jobs[0].delivery.channel.as_deref(), Some("telegram"));
        assert_eq!(jobs[0].delivery.to.as_deref(), Some("12345"));
        assert!(!jobs[0].delivery.best_effort);
    }

    #[test]
    fn cli_add_with_thread_persists_thread_id() {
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
                delivery: crate::CronDeliveryArgs {
                    delivery_channel: Some("webhook".into()),
                    delivery_to: Some("hook-1".into()),
                    delivery_thread: Some("thread-9".into()),
                    no_best_effort: false,
                    best_effort: false,
                },
                command: "echo ok".into(),
            },
            &config,
        )
        .unwrap();

        let jobs = list_jobs(&config).unwrap();
        assert_eq!(jobs[0].delivery.thread_id.as_deref(), Some("thread-9"));
        assert!(jobs[0].delivery.best_effort);
    }

    #[test]
    fn cli_add_without_delivery_flags_defaults_to_none() {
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
                delivery: crate::CronDeliveryArgs::default(),
                command: "echo ok".into(),
            },
            &config,
        )
        .unwrap();

        let jobs = list_jobs(&config).unwrap();
        assert_eq!(jobs[0].delivery.mode, "none");
    }

    #[test]
    fn cli_update_patches_delivery_config() {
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
                delivery: crate::CronDeliveryArgs::default(),
                command: "echo test".into(),
            },
            &config,
        )
        .unwrap();
        let id = list_jobs(&config).unwrap()[0].id.clone();

        handle_command(
            crate::CronCommands::Update {
                id: id.clone(),
                agent_alias: "test-agent".into(),
                expression: None,
                tz: None,
                command: None,
                name: None,
                allowed_tools: vec![],
                uses_memory: None,
                delivery: crate::CronDeliveryArgs {
                    delivery_channel: Some("discord".into()),
                    delivery_to: Some("chan-42".into()),
                    delivery_thread: None,
                    no_best_effort: false,
                    best_effort: false,
                },
            },
            &config,
        )
        .unwrap();

        let updated = get_job(&config, &id).unwrap();
        assert_eq!(updated.delivery.mode, "announce");
        assert_eq!(updated.delivery.channel.as_deref(), Some("discord"));
        assert_eq!(updated.delivery.to.as_deref(), Some("chan-42"));
        assert!(updated.delivery.best_effort);
    }

    #[test]
    fn cli_update_rejects_announce_without_recipient() {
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
                delivery: crate::CronDeliveryArgs::default(),
                command: "echo test".into(),
            },
            &config,
        )
        .unwrap();
        let id = list_jobs(&config).unwrap()[0].id.clone();

        // --channel without --to is an incomplete announce config; the update
        // path must reject it rather than persist an unroutable delivery.
        let result = handle_command(
            crate::CronCommands::Update {
                id,
                agent_alias: "test-agent".into(),
                expression: None,
                tz: None,
                command: None,
                name: None,
                allowed_tools: vec![],
                uses_memory: None,
                delivery: crate::CronDeliveryArgs {
                    delivery_channel: Some("telegram".into()),
                    delivery_to: None,
                    delivery_thread: None,
                    no_best_effort: false,
                    best_effort: false,
                },
            },
            &config,
        );
        let err = result.expect_err("announce without --to must be rejected");
        assert!(
            err.to_string().contains("delivery.to is required"),
            "unexpected error: {err}"
        );
    }

    /// Delivery flags on `update` are a patch, not a replacement: changing the
    /// destination must not silently clear the thread id or reset the
    /// best-effort policy the job already had.
    #[test]
    fn cli_update_preserves_unspecified_delivery_fields() {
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
                delivery: crate::CronDeliveryArgs {
                    delivery_channel: Some("telegram".into()),
                    delivery_to: Some("111".into()),
                    delivery_thread: Some("t-1".into()),
                    no_best_effort: true,
                    best_effort: false,
                },
                command: "echo test".into(),
            },
            &config,
        )
        .unwrap();
        let id = list_jobs(&config).unwrap()[0].id.clone();

        handle_command(
            crate::CronCommands::Update {
                id: id.clone(),
                agent_alias: "test-agent".into(),
                expression: None,
                tz: None,
                command: None,
                name: None,
                allowed_tools: vec![],
                uses_memory: None,
                delivery: crate::CronDeliveryArgs {
                    delivery_channel: Some("discord".into()),
                    delivery_to: Some("222".into()),
                    delivery_thread: None,
                    no_best_effort: false,
                    best_effort: false,
                },
            },
            &config,
        )
        .unwrap();

        let updated = get_job(&config, &id).unwrap();
        assert_eq!(updated.delivery.channel.as_deref(), Some("discord"));
        assert_eq!(updated.delivery.to.as_deref(), Some("222"));
        assert_eq!(
            updated.delivery.thread_id.as_deref(),
            Some("t-1"),
            "thread id must survive a channel/recipient change"
        );
        assert!(
            !updated.delivery.best_effort,
            "best_effort=false must survive a channel/recipient change"
        );
    }

    /// `--thread` alone amends the destination of an announcing job without
    /// restating the channel and recipient.
    #[test]
    fn cli_update_thread_alone_patches_existing_delivery() {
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
                delivery: crate::CronDeliveryArgs {
                    delivery_channel: Some("webhook".into()),
                    delivery_to: Some("hook-1".into()),
                    delivery_thread: None,
                    no_best_effort: false,
                    best_effort: false,
                },
                command: "echo test".into(),
            },
            &config,
        )
        .unwrap();
        let id = list_jobs(&config).unwrap()[0].id.clone();

        handle_command(
            crate::CronCommands::Update {
                id: id.clone(),
                agent_alias: "test-agent".into(),
                expression: None,
                tz: None,
                command: None,
                name: None,
                allowed_tools: vec![],
                uses_memory: None,
                delivery: crate::CronDeliveryArgs {
                    delivery_channel: None,
                    delivery_to: None,
                    delivery_thread: Some("t-99".into()),
                    no_best_effort: false,
                    best_effort: false,
                },
            },
            &config,
        )
        .unwrap();

        let updated = get_job(&config, &id).unwrap();
        assert_eq!(updated.delivery.channel.as_deref(), Some("webhook"));
        assert_eq!(updated.delivery.to.as_deref(), Some("hook-1"));
        assert_eq!(updated.delivery.thread_id.as_deref(), Some("t-99"));
    }

    /// `--no-best-effort` alone is a real request. It must reach the job rather
    /// than being read as "no delivery flags given".
    #[test]
    fn cli_update_no_best_effort_alone_patches_policy() {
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
                delivery: crate::CronDeliveryArgs {
                    delivery_channel: Some("telegram".into()),
                    delivery_to: Some("111".into()),
                    delivery_thread: None,
                    no_best_effort: false,
                    best_effort: false,
                },
                command: "echo test".into(),
            },
            &config,
        )
        .unwrap();
        let id = list_jobs(&config).unwrap()[0].id.clone();
        assert!(get_job(&config, &id).unwrap().delivery.best_effort);

        handle_command(
            crate::CronCommands::Update {
                id: id.clone(),
                agent_alias: "test-agent".into(),
                expression: None,
                tz: None,
                command: None,
                name: None,
                allowed_tools: vec![],
                uses_memory: None,
                delivery: crate::CronDeliveryArgs {
                    delivery_channel: None,
                    delivery_to: None,
                    delivery_thread: None,
                    no_best_effort: true,
                    best_effort: false,
                },
            },
            &config,
        )
        .unwrap();

        let updated = get_job(&config, &id).unwrap();
        assert!(!updated.delivery.best_effort);
        assert_eq!(
            updated.delivery.channel.as_deref(),
            Some("telegram"),
            "destination must be preserved"
        );
    }

    /// `--best-effort` restores the default after a `--no-best-effort`, so the
    /// policy is reversible from the CLI.
    #[test]
    fn cli_update_best_effort_restores_default() {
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
                delivery: crate::CronDeliveryArgs {
                    delivery_channel: Some("telegram".into()),
                    delivery_to: Some("111".into()),
                    delivery_thread: None,
                    no_best_effort: true,
                    best_effort: false,
                },
                command: "echo test".into(),
            },
            &config,
        )
        .unwrap();
        let id = list_jobs(&config).unwrap()[0].id.clone();
        assert!(!get_job(&config, &id).unwrap().delivery.best_effort);

        handle_command(
            crate::CronCommands::Update {
                id: id.clone(),
                agent_alias: "test-agent".into(),
                expression: None,
                tz: None,
                command: None,
                name: None,
                allowed_tools: vec![],
                uses_memory: None,
                delivery: crate::CronDeliveryArgs {
                    delivery_channel: None,
                    delivery_to: None,
                    delivery_thread: None,
                    no_best_effort: false,
                    best_effort: true,
                },
            },
            &config,
        )
        .unwrap();

        assert!(get_job(&config, &id).unwrap().delivery.best_effort);
    }

    /// `--no-best-effort` on create is a delivery request with no destination.
    /// It must fail validation rather than be silently dropped.
    #[test]
    fn cli_add_no_best_effort_without_destination_is_rejected() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let result = handle_command(
            crate::CronCommands::Add {
                expression: "*/5 * * * *".into(),
                agent_alias: "test-agent".into(),
                tz: None,
                prompt: false,
                allowed_tools: vec![],
                uses_memory: None,
                delivery: crate::CronDeliveryArgs {
                    delivery_channel: None,
                    delivery_to: None,
                    delivery_thread: None,
                    no_best_effort: true,
                    best_effort: false,
                },
                command: "echo ok".into(),
            },
            &config,
        );

        let err = result.expect_err("--no-best-effort with no destination must be rejected");
        assert!(
            err.to_string().contains("delivery.channel is required"),
            "unexpected error: {err}"
        );
        assert!(
            list_jobs(&config).unwrap().is_empty(),
            "no job should have been created"
        );
    }

    /// A job with delivery off has nothing worth preserving, so a stale channel
    /// left in the stored row must not be resurrected by an unrelated flag.
    #[test]
    fn cli_update_does_not_resurrect_disabled_delivery() {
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
                delivery: crate::CronDeliveryArgs::default(),
                command: "echo test".into(),
            },
            &config,
        )
        .unwrap();
        let id = list_jobs(&config).unwrap()[0].id.clone();
        assert_eq!(get_job(&config, &id).unwrap().delivery.mode, "none");

        let result = handle_command(
            crate::CronCommands::Update {
                id: id.clone(),
                agent_alias: "test-agent".into(),
                expression: None,
                tz: None,
                command: None,
                name: None,
                allowed_tools: vec![],
                uses_memory: None,
                delivery: crate::CronDeliveryArgs {
                    delivery_channel: None,
                    delivery_to: None,
                    delivery_thread: Some("t-1".into()),
                    no_best_effort: false,
                    best_effort: false,
                },
            },
            &config,
        );

        let err = result.expect_err("thread alone cannot enable delivery from scratch");
        assert!(
            err.to_string().contains("delivery.channel is required"),
            "unexpected error: {err}"
        );
        assert_eq!(
            get_job(&config, &id).unwrap().delivery.mode,
            "none",
            "rejected update must leave the stored job untouched"
        );
    }

    #[test]
    fn cli_update_command_rewrites_agent_prompt_not_unused_command_column() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        handle_command(
            crate::CronCommands::Add {
                expression: "*/5 * * * *".into(),
                agent_alias: "test-agent".into(),
                tz: None,
                prompt: true,
                allowed_tools: vec![],
                uses_memory: None,
                delivery: crate::CronDeliveryArgs::default(),
                command: "old prompt".into(),
            },
            &config,
        )
        .unwrap();
        let id = list_jobs(&config).unwrap()[0].id.clone();
        let created = get_job(&config, &id).unwrap();
        assert_eq!(created.job_type, JobType::Agent);
        assert_eq!(created.prompt.as_deref(), Some("old prompt"));
        assert_eq!(created.command, "");

        handle_command(
            crate::CronCommands::Update {
                id: id.clone(),
                agent_alias: "test-agent".into(),
                expression: None,
                tz: None,
                command: Some("new overnight digest".into()),
                name: None,
                allowed_tools: vec![],
                uses_memory: None,
                delivery: crate::CronDeliveryArgs::default(),
            },
            &config,
        )
        .unwrap();

        let updated = get_job(&config, &id).unwrap();
        assert_eq!(updated.prompt.as_deref(), Some("new overnight digest"));
        assert_eq!(
            updated.command, "",
            "agent jobs must not persist --command on the unused command column"
        );
        assert_eq!(
            cron_update_payload_confirmation(
                &updated.job_type,
                &updated.command,
                updated.prompt.as_deref(),
            ),
            get_required_cli_string_with_args("cli-cron-prompt", &[("v", "new overnight digest")]),
            "update confirmation must show the remapped prompt, not the empty command column"
        );
        assert_ne!(
            cron_update_payload_confirmation(
                &updated.job_type,
                &updated.command,
                updated.prompt.as_deref(),
            ),
            get_required_cli_string_with_args("cli-cron-cmd", &[("v", "")])
        );
    }

    #[test]
    fn cli_update_command_still_rewrites_shell_command() {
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
                delivery: crate::CronDeliveryArgs::default(),
                command: "echo old".into(),
            },
            &config,
        )
        .unwrap();
        let id = list_jobs(&config).unwrap()[0].id.clone();

        handle_command(
            crate::CronCommands::Update {
                id: id.clone(),
                agent_alias: "test-agent".into(),
                expression: None,
                tz: None,
                command: Some("echo new".into()),
                name: None,
                allowed_tools: vec![],
                uses_memory: None,
                delivery: crate::CronDeliveryArgs::default(),
            },
            &config,
        )
        .unwrap();

        let updated = get_job(&config, &id).unwrap();
        assert_eq!(updated.job_type, JobType::Shell);
        assert_eq!(updated.command, "echo new");
        assert_eq!(updated.prompt, None);
        assert_eq!(
            cron_update_payload_confirmation(
                &updated.job_type,
                &updated.command,
                updated.prompt.as_deref(),
            ),
            get_required_cli_string_with_args("cli-cron-cmd", &[("v", "echo new")]),
            "shell update confirmation must keep printing the command column"
        );
    }

    #[test]
    fn cli_update_confirmation_renders_prompt_for_agent_jobs() {
        let line =
            cron_update_payload_confirmation(&JobType::Agent, "", Some("new overnight digest"));
        assert_eq!(
            line,
            get_required_cli_string_with_args("cli-cron-prompt", &[("v", "new overnight digest")])
        );
        assert_ne!(
            line,
            get_required_cli_string_with_args("cli-cron-cmd", &[("v", "")]),
            "agent confirmation must not fall through to an empty cli-cron-cmd line"
        );
    }

    #[test]
    fn cli_update_confirmation_renders_command_for_shell_jobs() {
        let line = cron_update_payload_confirmation(&JobType::Shell, "echo new", None);
        assert_eq!(
            line,
            get_required_cli_string_with_args("cli-cron-cmd", &[("v", "echo new")])
        );
    }

    fn sample_run(output: Option<&str>, duration_ms: Option<i64>) -> CronRun {
        CronRun {
            id: 7,
            job_id: "abcdef1234567890".into(),
            started_at: "2026-10-19T08:30:00Z".parse().unwrap(),
            finished_at: "2026-10-19T08:30:01Z".parse().unwrap(),
            status: "ok".into(),
            output: output.map(str::to_string),
            duration_ms,
            execution: Some("ok".into()),
            delivery: Some("not_required".into()),
            persistence: Some("not_bound".into()),
            principal: None,
            executing_agent: None,
            job_source: None,
            owner_agent: None,
        }
    }

    #[test]
    fn cron_runs_line_renders_fields_and_full_job_id() {
        let run = sample_run(Some("first line of output"), Some(1500));
        let line = format_run_line(&run);
        assert!(line.contains("2026-10-19T08:30:00+00:00"), "line: {line}");
        assert!(line.contains("abcdef1234567890"), "line: {line}");
        assert!(line.contains("ok"), "line: {line}");
        assert!(line.contains("1500ms"), "line: {line}");
        assert!(line.contains("first line of output"), "line: {line}");
    }

    #[test]
    fn cron_runs_line_falls_back_to_n_a_for_missing_output_and_duration() {
        let line = format_run_line(&sample_run(None, None));
        assert!(line.contains("n/a"), "line: {line}");
    }

    #[test]
    fn cron_runs_preview_keeps_first_line_and_caps_at_80_chars() {
        let long_line = "x".repeat(120);
        let preview = output_preview(&long_line);
        assert!(preview.chars().count() <= 81, "preview: {preview}");
        assert!(preview.ends_with('…'), "preview: {preview}");

        let multi_line = "hello\nworld hidden";
        let preview = output_preview(multi_line);
        assert_eq!(preview, "hello…");

        let short = "short output";
        assert_eq!(output_preview(short), "short output");
    }

    #[test]
    fn cron_runs_preview_escapes_terminal_controls() {
        // A carriage return from progress-style output must render as visible
        // text, not move the cursor back over the history row.
        let preview = output_preview("progress\rfinished");
        assert!(!preview.contains('\r'), "preview: {preview}");
        assert!(
            preview.contains("progress\\rfinished"),
            "preview: {preview}"
        );

        // An ANSI colour/reset sequence must not reach the terminal.
        let preview = output_preview("\u{1b}[31mred\u{1b}[0m");
        assert!(!preview.contains('\u{1b}'), "preview: {preview}");
        assert!(preview.contains("\\u{1b}[31m"), "preview: {preview}");

        // The whole row stays a single intact line even with embedded controls.
        let line = format_run_line(&sample_run(Some("progress\rfinished"), Some(1)));
        assert!(!line.contains('\r'), "line: {line}");
        assert!(line.contains("progress\\rfinished"), "line: {line}");

        // Line structure comes from the raw output: a control character on a
        // later line must not merge lines or leak into the preview.
        let preview = output_preview("ok\n\u{1b}[2Jhidden");
        assert_eq!(preview, "ok…");
    }

    #[test]
    fn cron_runs_preview_keeps_unicode_and_backslashes_unescaped() {
        let preview = output_preview("Путь C:\\Users\\tmp готов");
        assert_eq!(preview, "Путь C:\\Users\\tmp готов");
    }

    #[test]
    fn cron_runs_preview_escapes_bidi_controls() {
        // Boundary characters of both bidi formatter ranges must render as
        // visible escapes so retained output cannot reorder the terminal.
        for ch in ['\u{202a}', '\u{202e}', '\u{2066}', '\u{2069}'] {
            let preview = output_preview(&format!("a{ch}b"));
            assert!(!preview.contains(ch), "preview: {preview}");
            assert!(
                preview.contains(&ch.escape_debug().to_string()),
                "preview: {preview}"
            );
        }

        let line = format_run_line(&sample_run(Some("a\u{202a}b"), Some(1)));
        assert!(!line.contains('\u{202a}'), "line: {line}");
        assert!(line.contains("a\\u{202a}b"), "line: {line}");
    }

    #[test]
    fn cron_runs_preview_falls_back_to_n_a_for_blank_output() {
        assert_eq!(output_preview(""), "n/a");
        assert_eq!(output_preview("   "), "n/a");
        assert_eq!(output_preview("\n \n"), "n/a");

        let line = format_run_line(&sample_run(Some(""), Some(1)));
        assert!(line.contains("n/a"), "line: {line}");
    }

    fn cli_add_shell_job(config: &Config, command: &str) -> String {
        handle_command(
            crate::CronCommands::Add {
                expression: "*/5 * * * *".into(),
                agent_alias: "test-agent".into(),
                tz: None,
                prompt: false,
                allowed_tools: vec![],
                uses_memory: None,
                delivery: crate::CronDeliveryArgs::default(),
                command: command.into(),
            },
            config,
        )
        .unwrap();
        list_jobs(config)
            .unwrap()
            .into_iter()
            .find(|j| j.command == command)
            .map(|j| j.id)
            .expect("added job must be listed")
    }

    fn record_cli_run(config: &Config, job_id: &str, started_at: &str, output: &str) {
        let started: chrono::DateTime<chrono::Utc> = started_at.parse().unwrap();
        record_run(
            config,
            job_id,
            started,
            started,
            "ok",
            RunOutcomes {
                execution: "ok",
                delivery: "not_required",
                persistence: "not_bound",
            },
            RunProvenance {
                principal: None,
                executing_agent: None,
                job_source: Some("imperative"),
            },
            Some(output),
            0,
        )
        .unwrap();
    }

    #[test]
    fn cli_runs_with_job_filter_lists_only_that_jobs_runs() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job_a = cli_add_shell_job(&config, "echo a");
        let job_b = cli_add_shell_job(&config, "echo b");
        record_cli_run(&config, &job_a, "2026-10-19T08:00:00Z", "out-a");
        record_cli_run(&config, &job_b, "2026-10-19T09:00:00Z", "out-b");

        let lines = cron_runs_lines(&config, Some(&job_a), 10).unwrap();
        let rendered = lines.join("\n");
        assert!(rendered.contains("out-a"), "rendered: {rendered}");
        assert!(rendered.contains(&job_a), "rendered: {rendered}");
        assert!(!rendered.contains("out-b"), "rendered: {rendered}");
        assert!(!rendered.contains(&job_b), "rendered: {rendered}");

        // The full handler path must serve the filtered query too.
        handle_command(
            crate::CronCommands::Runs {
                job: Some(job_a),
                limit: 10,
            },
            &config,
        )
        .unwrap();
    }

    #[test]
    fn cli_runs_without_job_filter_lists_newest_first_across_jobs() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job_a = cli_add_shell_job(&config, "echo a");
        let job_b = cli_add_shell_job(&config, "echo b");
        record_cli_run(&config, &job_a, "2026-10-19T08:00:00Z", "out-a");
        record_cli_run(&config, &job_b, "2026-10-19T09:00:00Z", "out-b");

        let lines = cron_runs_lines(&config, None, 10).unwrap();
        let rendered = lines.join("\n");
        let pos_a = rendered.find("out-a").expect("run a must be listed");
        let pos_b = rendered.find("out-b").expect("run b must be listed");
        assert!(pos_b < pos_a, "newest run must come first: {rendered}");
        assert!(
            rendered.contains(&get_required_cli_string_with_args(
                "cli-cron-runs-header",
                &[("count", "2")]
            )),
            "rendered: {rendered}"
        );
    }

    #[test]
    fn cli_runs_with_empty_history_prints_none_message_without_header() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let lines = cron_runs_lines(&config, None, 10).unwrap();
        assert_eq!(
            lines,
            vec![get_required_cli_string("cli-cron-runs-none")],
            "empty history must print only the none message, no header"
        );

        // A real job that simply has not run yet hits the same branch.
        let job = cli_add_shell_job(&config, "echo quiet");
        let lines = cron_runs_lines(&config, Some(&job), 10).unwrap();
        assert_eq!(
            lines,
            vec![get_required_cli_string("cli-cron-runs-none")],
            "a job with no runs must print only the none message"
        );
    }

    #[test]
    fn cli_runs_with_unknown_job_id_reports_not_found() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let result = handle_command(
            crate::CronCommands::Runs {
                job: Some("no-such-job".into()),
                limit: 10,
            },
            &config,
        );
        let err = result.expect_err("unknown job id must not read as empty history");
        assert!(
            err.to_string().contains("Cron job 'no-such-job' not found"),
            "unexpected error: {err}"
        );
    }
}
