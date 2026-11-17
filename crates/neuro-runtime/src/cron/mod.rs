use crate::security::SecurityPolicy;
use anyhow::{Result, bail};
use neuro_api::runtime_traits::RuntimeAdapter;
use neuro_config::schema::{Config, CronShellOutputFormat};

pub mod activity;
mod restart_anchor;
mod schedule;
mod store;
mod types;

#[cfg(feature = "plugins-wasm")]
pub mod outbox;
pub mod scheduler;
pub mod task_ui;

#[allow(unused_imports)]
pub use restart_anchor::{
    DaemonLifecycleState, LastSessionStats, compute_next_run, last_session_stats_path,
    lifecycle_state_path, read_last_session_stats, read_lifecycle_state, read_restart_anchor,
    record_daemon_start_once, record_daemon_stop, reschedule_pending_after_restart_jobs,
};

#[allow(unused_imports)]
pub use schedule::{
    next_run_for_schedule, normalize_expression, schedule_cron_expression, validate_schedule,
};
#[allow(unused_imports)]
pub use store::{
    RunOutcomes, RunProvenance, add_agent_job, all_overdue_jobs, claim_job, claim_job_for_agent,
    claim_job_for_agent_with_token, clear_stale_locks, due_jobs, get_job, get_job_for_agent,
    job_not_found, list_jobs, list_jobs_by_agent, list_runs, list_runs_for_agent, record_last_run,
    record_last_run_with_status, record_run, release_job, release_job_for_token, remove_job,
    remove_job_for_agent, remove_jobs_by_agent, rename_jobs_by_agent, reschedule_after_run,
    reschedule_after_run_with_status, resolve_job_id_or_name, skip_missed_run,
    sync_declarative_jobs, update_job, update_job_for_agent, update_job_next_run,
};
pub use task_ui::{
    CronTaskPage, TaskNav, build_cron_task_page, cron_task_page_from_config,
    cron_task_page_with_ai, format_schedule, generate_cron_ai_summary, parse_task_callback,
};
pub(crate) use store::{finish_agent_claim, update_job_authorized};
#[cfg(test)]
pub(crate) use store::{
    force_release_failure_for_tests, notify_patch_writer_wait_for_test,
    reset_write_connection_count_for_tests, write_connection_count_for_tests,
};
pub use types::{
    CronJob, CronJobPatch, CronRun, DeliveryConfig, JobType, Schedule, SessionTarget,
    deserialize_maybe_stringified,
};

/// Channel names exposed by the cron tool schemas. Actual runtime delivery is
/// provided by the registered channel delivery handler, not this static enum.
pub(crate) const CRON_DELIVERY_SCHEMA_CHANNELS: &[&str] = &[
    "telegram",
    "discord",
    "slack",
    "mattermost",
    "matrix",
    "qq",
    "whatsapp",
    "webhook",
    "lark",
    "feishu",
    "dingtalk",
    "wechat",
    "signal",
    "email",
];

/// JSON Schema `pattern` for a cron delivery channel.
///
/// Accepts either a bare channel type (`telegram`) or a configured instance's
/// composite key (`telegram.work`). The tool descriptions recommend the
/// composite form, and a bare-type enum would reject exactly what they
/// recommend — `cron_update` in particular has no other unambiguous way to
/// select one instance in a multi-instance setup.
///
/// Built from `CRON_DELIVERY_SCHEMA_CHANNELS` so the supported types stay
/// declared once.
pub(crate) fn cron_delivery_channel_pattern() -> String {
    format!(
        "^({})(\\.[A-Za-z0-9_-]+)?$",
        CRON_DELIVERY_SCHEMA_CHANNELS.join("|")
    )
}

/// Validate a shell command against an agent's security policy
/// (allowlist + risk gate). `agent_alias` names the agent under whose
/// risk profile the command will run. Returns `Ok(())` if the command
/// passes all checks, or an error describing why it was blocked.
pub fn validate_shell_command(
    config: &Config,
    agent_alias: &str,
    command: &str,
    approved: bool,
) -> Result<()> {
    let security = SecurityPolicy::for_agent(config, agent_alias)?;
    let runtime = crate::platform::create_runtime(&config.runtime)?;
    validate_shell_command_with_security(runtime.as_ref(), &security, command, approved)
}

/// Validate a shell command using an existing `SecurityPolicy` instance.
/// Preferred when the caller already holds a `SecurityPolicy` (e.g. scheduler).
pub fn validate_shell_command_with_security(
    runtime: &dyn RuntimeAdapter,
    security: &SecurityPolicy,
    command: &str,
    approved: bool,
) -> Result<()> {
    security
        .validate_command_execution_for_shell(command, approved, runtime.shell_dialect())
        .map(|_| ())
        .map_err(|reason| {
            ::neuro_log::record!(
                WARN,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Reject)
                    .with_outcome(::neuro_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"reason": reason.to_string()})),
                "cron shell command rejected by security policy"
            );
            anyhow::Error::msg(format!("blocked by security policy: {reason}"))
        })
}

pub(crate) fn add_shell_job_with_runtime(
    config: &Config,
    runtime: &dyn RuntimeAdapter,
    security: &SecurityPolicy,
    agent_alias: &str,
    name: Option<String>,
    schedule: Schedule,
    command: &str,
    delivery: Option<DeliveryConfig>,
    approved: bool,
) -> Result<CronJob> {
    validate_shell_command_with_security(runtime, security, command, approved)?;
    store::add_shell_job_with_format(
        config,
        agent_alias,
        name,
        schedule,
        command,
        delivery,
        CronShellOutputFormat::default(),
        || Ok(()),
    )
}

pub fn validate_delivery_config(delivery: Option<&DeliveryConfig>) -> Result<()> {
    let Some(delivery) = delivery else {
        return Ok(());
    };

    if delivery.mode.eq_ignore_ascii_case("none") {
        return Ok(());
    }
    if !delivery.mode.eq_ignore_ascii_case("announce") {
        bail!("unsupported delivery mode: {}", delivery.mode);
    }

    let channel = delivery.channel.as_deref().map(str::trim);
    if channel.filter(|value| !value.is_empty()).is_none() {
        bail!("delivery.channel is required for announce mode");
    }

    let has_target = delivery
        .to
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    if !has_target {
        bail!("delivery.to is required for announce mode");
    }

    Ok(())
}

pub fn add_shell_job_with_approval(
    config: &Config,
    agent_alias: &str,
    name: Option<String>,
    schedule: Schedule,
    command: &str,
    delivery: Option<DeliveryConfig>,
    approved: bool,
) -> Result<CronJob> {
    add_shell_job_with_approval_and_format(
        config,
        agent_alias,
        name,
        schedule,
        command,
        delivery,
        approved,
        CronShellOutputFormat::default(),
    )
}

/// Like `add_shell_job_with_approval` but with an explicit shell output format.
pub fn add_shell_job_with_approval_and_format(
    config: &Config,
    agent_alias: &str,
    name: Option<String>,
    schedule: Schedule,
    command: &str,
    delivery: Option<DeliveryConfig>,
    approved: bool,
    shell_output_format: CronShellOutputFormat,
) -> Result<CronJob> {
    add_shell_job_authorized(
        config,
        agent_alias,
        name,
        schedule,
        command,
        delivery,
        approved,
        shell_output_format,
        || Ok(()),
    )
}

/// Check the shell policy before opening storage and acquire the caller's
/// authority after SQLite grants the writer. The guard spans the insert and commit.
pub(crate) fn add_shell_job_authorized<G>(
    config: &Config,
    agent_alias: &str,
    name: Option<String>,
    schedule: Schedule,
    command: &str,
    delivery: Option<DeliveryConfig>,
    approved: bool,
    shell_output_format: CronShellOutputFormat,
    authorize: impl FnOnce() -> Result<G>,
) -> Result<CronJob> {
    validate_shell_command(config, agent_alias, command, approved)?;
    store::add_shell_job_with_format(
        config,
        agent_alias,
        name,
        schedule,
        command,
        delivery,
        shell_output_format,
        authorize,
    )
}

/// Agent jobs execute [`CronJob::prompt`], not [`CronJob::command`]. Callers
/// that only have a `command` field (CLI `--command`, some tool payloads)
/// must not persist that text on the unused command column or run shell-policy
/// validation against a natural-language prompt. Matches `PATCH /api/cron`
/// (`command.or(prompt)` on agent jobs).
fn remap_agent_command_patch(
    config: &Config,
    job_id: &str,
    mut patch: CronJobPatch,
) -> Result<CronJobPatch> {
    if patch.command.is_none() {
        return Ok(patch);
    }
    let existing = get_job(config, job_id)?;
    if existing.job_type == JobType::Agent {
        patch.prompt = patch.command.take().or(patch.prompt);
    }
    Ok(patch)
}

/// Update a job with security validation for shell-command patches.
/// Validates a new shell command against the named agent's risk profile
/// before persisting. Agent jobs remap `command` onto `prompt` first.
pub fn update_shell_job_with_approval(
    config: &Config,
    agent_alias: &str,
    job_id: &str,
    patch: CronJobPatch,
    approved: bool,
) -> Result<CronJob> {
    let patch = remap_agent_command_patch(config, job_id, patch)?;
    if patch.command.is_none() {
        return update_job(config, job_id, patch);
    }

    let security = SecurityPolicy::for_agent(config, agent_alias)?;
    let runtime = crate::platform::create_runtime(&config.runtime)?;
    // `owner: None` — this is the OPERATOR entry point, used by the gateway API
    // and the CLI. Its `agent_alias` names whose risk profile validates the
    // command, which is not necessarily the job's owner: patching an agent-type
    // job's prompt is not agent-gated at all and may omit the agent entirely.
    // Scoping here would stop an operator patching a job.
    update_shell_job_with_runtime(
        config,
        runtime.as_ref(),
        &security,
        None,
        job_id,
        patch,
        approved,
    )
}

pub(crate) fn update_shell_job_with_runtime(
    config: &Config,
    runtime: &dyn RuntimeAdapter,
    security: &SecurityPolicy,
    // Some(alias) for an agent-facing call, which carries the ownership test
    // into the write; None for operator callers, which have no owning agent.
    owner: Option<&str>,
    job_id: &str,
    patch: CronJobPatch,
    approved: bool,
) -> Result<CronJob> {
    let patch = remap_agent_command_patch(config, job_id, patch)?;
    if let Some(command) = patch.command.as_deref() {
        validate_shell_command_with_security(runtime, security, command, approved)?;
    }
    match owner {
        // Scoped: the ownership test travels with the write rather than being a
        // separate read the operator's rename cascade can slip between.
        Some(agent_alias) => update_job_for_agent(config, job_id, agent_alias, patch),
        None => update_job(config, job_id, patch),
    }
}

/// Create a one-shot validated shell job from a delay string (e.g. "30m").
pub fn add_once_validated(
    config: &Config,
    agent_alias: &str,
    delay: &str,
    command: &str,
    delivery: Option<DeliveryConfig>,
    approved: bool,
) -> Result<CronJob> {
    let security = SecurityPolicy::for_agent(config, agent_alias)?;
    let runtime = crate::platform::create_runtime(&config.runtime)?;
    add_once_validated_with_runtime(
        config,
        runtime.as_ref(),
        &security,
        agent_alias,
        delay,
        command,
        delivery,
        approved,
    )
}

pub(crate) fn add_once_validated_with_runtime(
    config: &Config,
    runtime: &dyn RuntimeAdapter,
    security: &SecurityPolicy,
    agent_alias: &str,
    delay: &str,
    command: &str,
    delivery: Option<DeliveryConfig>,
    approved: bool,
) -> Result<CronJob> {
    let duration = parse_delay(delay)?;
    let at = chrono::Utc::now() + duration;
    add_once_at_validated_with_runtime(
        config,
        runtime,
        security,
        agent_alias,
        at,
        command,
        delivery,
        approved,
    )
}

/// Create a one-shot validated shell job at an absolute timestamp.
pub fn add_once_at_validated(
    config: &Config,
    agent_alias: &str,
    at: chrono::DateTime<chrono::Utc>,
    command: &str,
    delivery: Option<DeliveryConfig>,
    approved: bool,
) -> Result<CronJob> {
    let security = SecurityPolicy::for_agent(config, agent_alias)?;
    let runtime = crate::platform::create_runtime(&config.runtime)?;
    add_once_at_validated_with_runtime(
        config,
        runtime.as_ref(),
        &security,
        agent_alias,
        at,
        command,
        delivery,
        approved,
    )
}

pub(crate) fn add_once_at_validated_with_runtime(
    config: &Config,
    runtime: &dyn RuntimeAdapter,
    security: &SecurityPolicy,
    agent_alias: &str,
    at: chrono::DateTime<chrono::Utc>,
    command: &str,
    delivery: Option<DeliveryConfig>,
    approved: bool,
) -> Result<CronJob> {
    let schedule = Schedule::At { at };
    add_shell_job_with_runtime(
        config,
        runtime,
        security,
        agent_alias,
        None,
        schedule,
        command,
        delivery,
        approved,
    )
}

// Convenience wrappers for CLI paths (default approved=false).

pub fn add_shell_job(
    config: &Config,
    agent_alias: &str,
    name: Option<String>,
    schedule: Schedule,
    command: &str,
) -> Result<CronJob> {
    add_shell_job_with_approval_and_format(
        config,
        agent_alias,
        name,
        schedule,
        command,
        None,
        false,
        CronShellOutputFormat::default(),
    )
}

pub fn add_job(
    config: &Config,
    agent_alias: &str,
    expression: &str,
    command: &str,
) -> Result<CronJob> {
    let schedule = Schedule::Cron {
        expr: expression.to_string(),
        tz: None,
    };
    add_shell_job(config, agent_alias, None, schedule, command)
}

#[allow(clippy::needless_pass_by_value)]
pub fn add_once(
    config: &Config,
    agent_alias: &str,
    delay: &str,
    command: &str,
    delivery: Option<DeliveryConfig>,
) -> Result<CronJob> {
    add_once_validated(config, agent_alias, delay, command, delivery, false)
}

pub fn add_once_at(
    config: &Config,
    agent_alias: &str,
    at: chrono::DateTime<chrono::Utc>,
    command: &str,
    delivery: Option<DeliveryConfig>,
) -> Result<CronJob> {
    add_once_at_validated(config, agent_alias, at, command, delivery, false)
}

pub fn pause_job(config: &Config, id: &str) -> Result<CronJob> {
    update_job(
        config,
        id,
        CronJobPatch {
            enabled: Some(false),
            ..CronJobPatch::default()
        },
    )
}

pub fn resume_job(config: &Config, id: &str) -> Result<CronJob> {
    update_job(
        config,
        id,
        CronJobPatch {
            enabled: Some(true),
            ..CronJobPatch::default()
        },
    )
}

/// Pause a job the calling agent owns. The ownership test travels with the
/// write; see `store::remove_job_for_agent`.
pub fn pause_job_for_agent(config: &Config, id: &str, agent_alias: &str) -> Result<CronJob> {
    update_job_for_agent(
        config,
        id,
        agent_alias,
        CronJobPatch {
            enabled: Some(false),
            ..CronJobPatch::default()
        },
    )
}

/// Resume a job the calling agent owns.
pub fn resume_job_for_agent(config: &Config, id: &str, agent_alias: &str) -> Result<CronJob> {
    update_job_for_agent(
        config,
        id,
        agent_alias,
        CronJobPatch {
            enabled: Some(true),
            ..CronJobPatch::default()
        },
    )
}

pub fn parse_delay(input: &str) -> Result<chrono::Duration> {
    let input = input.trim();
    if input.is_empty() {
        anyhow::bail!("delay must not be empty");
    }
    let split = input
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(input.len());
    let (num, unit) = input.split_at(split);
    let amount: i64 = num.parse()?;
    let unit = if unit.is_empty() { "m" } else { unit };
    let duration = match unit {
        "s" => chrono::Duration::seconds(amount),
        "m" => chrono::Duration::minutes(amount),
        "h" => chrono::Duration::hours(amount),
        "d" => chrono::Duration::days(amount),
        _ => anyhow::bail!("unsupported delay unit '{unit}', use s/m/h/d"),
    };
    Ok(duration)
}

/// Register a `default` agent whose risk/runtime profiles resolve, so
/// `validate_shell_command` can look up a policy instead of bailing with
/// "has no resolvable risk_profile". Mirrors the seeding used by the
/// `cron_add`/`cron_update` tool tests.
#[cfg(test)]
fn seed_default_agent(config: &mut Config) {
    config.risk_profiles.entry("default".into()).or_default();
    config.runtime_profiles.entry("default".into()).or_default();
    config
        .providers
        .models
        .ensure("openrouter", "default")
        .expect("known family");
    config
        .agents
        .entry("default".into())
        .or_insert(neuro_config::schema::AliasedAgentConfig {
            model_provider: "openrouter.default".into(),
            risk_profile: "default".into(),
            runtime_profile: "default".into(),
            ..Default::default()
        });
}

#[cfg(test)]
mod security_validation_tests {
    use super::*;
    use tempfile::TempDir;

    fn test_config(tmp: &TempDir) -> Config {
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_default_agent(&mut config);
        std::fs::create_dir_all(&config.data_dir).unwrap();
        config
    }

    #[test]
    fn update_security_allows_safe_command() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let security = SecurityPolicy::from_risk_profile(
            &neuro_config::schema::RiskProfileConfig::default(),
            &config.data_dir,
        );
        assert!(security.is_command_allowed("echo safe"));
    }

    #[test]
    fn scheduler_path_validates_shell_command() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config
            .risk_profiles
            .entry("default".into())
            .or_default()
            .allowed_commands = vec!["echo".into()];
        config
            .risk_profiles
            .entry("default".into())
            .or_default()
            .level = crate::security::AutonomyLevel::Supervised;

        let security = SecurityPolicy::from_risk_profile(
            &neuro_config::schema::RiskProfileConfig::default(),
            &config.data_dir,
        );
        let runtime = crate::platform::create_runtime(&config.runtime).unwrap();
        // Simulate scheduler validation path
        let result = validate_shell_command_with_security(
            runtime.as_ref(),
            &security,
            "curl https://example.com",
            false,
        );
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("blocked by security policy")
        );
    }
}

#[cfg(test)]
mod validate_delivery_tests {
    use super::*;
    use crate::cron::types::DeliveryConfig;

    #[test]
    fn validate_delivery_accepts_webhook_with_thread_id() {
        let delivery = DeliveryConfig {
            mode: "announce".into(),
            channel: Some("webhook".into()),
            to: Some("user-42".into()),
            thread_id: Some("conv-99".into()),
            best_effort: true,
        };
        validate_delivery_config(Some(&delivery)).expect("webhook with thread_id must validate");
    }

    #[test]
    fn validate_delivery_accepts_webhook_without_thread_id() {
        let delivery = DeliveryConfig {
            mode: "announce".into(),
            channel: Some("webhook".into()),
            to: Some("user-42".into()),
            thread_id: None,
            best_effort: true,
        };
        validate_delivery_config(Some(&delivery)).expect("webhook without thread_id must validate");
    }
}

#[cfg(test)]
mod remap_agent_command_tests {
    use super::*;
    use crate::security::AutonomyLevel;
    use tempfile::TempDir;

    const TEST_AGENT: &str = "test-agent";

    fn test_config(tmp: &TempDir) -> Config {
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        config
            .risk_profiles
            .entry(TEST_AGENT.to_string())
            .or_default()
            .allowed_commands = vec!["echo".into()];
        config
            .risk_profiles
            .entry(TEST_AGENT.to_string())
            .or_default()
            .level = AutonomyLevel::Supervised;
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
            neuro_config::schema::AliasedAgentConfig {
                model_provider: format!("openrouter.{TEST_AGENT}").into(),
                risk_profile: TEST_AGENT.into(),
                runtime_profile: TEST_AGENT.into(),
                ..Default::default()
            },
        );
        config
    }

    #[test]
    fn update_maps_command_patch_onto_agent_prompt() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_agent_job(
            &config,
            TEST_AGENT,
            None,
            Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "old prompt",
            SessionTarget::Isolated,
            None,
            None,
            false,
            None,
            true,
        )
        .unwrap();

        let updated = update_shell_job_with_approval(
            &config,
            TEST_AGENT,
            &job.id,
            CronJobPatch {
                command: Some("summarize the overnight logs".into()),
                ..CronJobPatch::default()
            },
            false,
        )
        .unwrap();

        assert_eq!(
            updated.prompt.as_deref(),
            Some("summarize the overnight logs")
        );
        assert_eq!(updated.command, "");
        assert_eq!(updated.job_type, JobType::Agent);
    }

    #[test]
    fn update_keeps_shell_command_patches_on_the_command_column() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, TEST_AGENT, "*/5 * * * *", "echo old").unwrap();

        let updated = update_shell_job_with_approval(
            &config,
            TEST_AGENT,
            &job.id,
            CronJobPatch {
                command: Some("echo new".into()),
                ..CronJobPatch::default()
            },
            false,
        )
        .unwrap();

        assert_eq!(updated.command, "echo new");
        assert_eq!(updated.prompt, None);
        assert_eq!(updated.job_type, JobType::Shell);
    }

    #[test]
    fn update_does_not_run_shell_policy_against_an_agent_prompt() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_agent_job(
            &config,
            TEST_AGENT,
            None,
            Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "old prompt",
            SessionTarget::Isolated,
            None,
            None,
            false,
            None,
            true,
        )
        .unwrap();

        let updated = update_shell_job_with_approval(
            &config,
            TEST_AGENT,
            &job.id,
            CronJobPatch {
                command: Some("curl https://example.com".into()),
                ..CronJobPatch::default()
            },
            false,
        )
        .expect("agent prompt text must not be validated as a shell command");

        assert_eq!(updated.prompt.as_deref(), Some("curl https://example.com"));
        assert_eq!(updated.command, "");
    }

    #[test]
    fn update_still_blocks_disallowed_shell_command_patches() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_job(&config, TEST_AGENT, "*/5 * * * *", "echo old").unwrap();

        let err = update_shell_job_with_approval(
            &config,
            TEST_AGENT,
            &job.id,
            CronJobPatch {
                command: Some("curl https://example.com".into()),
                ..CronJobPatch::default()
            },
            false,
        )
        .expect_err("shell jobs must still validate --command against policy");

        assert!(
            err.to_string().contains("blocked by security policy"),
            "unexpected error: {err}"
        );
        let unchanged = get_job(&config, &job.id).unwrap();
        assert_eq!(unchanged.command, "echo old");
    }

    #[test]
    fn update_name_only_leaves_agent_prompt_untouched() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_agent_job(
            &config,
            TEST_AGENT,
            None,
            Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "keep this prompt",
            SessionTarget::Isolated,
            None,
            None,
            false,
            None,
            true,
        )
        .unwrap();

        let updated = update_shell_job_with_approval(
            &config,
            TEST_AGENT,
            &job.id,
            CronJobPatch {
                name: Some("morning-digest".into()),
                ..CronJobPatch::default()
            },
            false,
        )
        .unwrap();

        assert_eq!(updated.name.as_deref(), Some("morning-digest"));
        assert_eq!(updated.prompt.as_deref(), Some("keep this prompt"));
        assert_eq!(updated.command, "");
    }
}

#[cfg(test)] // Tests exercise the runtime-level cron API (no root-crate CLI enums)
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn test_config(tmp: &TempDir) -> Config {
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        seed_default_agent(&mut config);
        std::fs::create_dir_all(&config.data_dir).unwrap();
        config
    }

    fn make_job(config: &Config, expr: &str, tz: Option<&str>, cmd: &str) -> CronJob {
        add_shell_job(
            config,
            "default",
            None,
            Schedule::Cron {
                expr: expr.into(),
                tz: tz.map(Into::into),
            },
            cmd,
        )
        .unwrap()
    }

    /// Apply an update through the same runtime entrypoint the CLI handler
    /// delegates to (`update_shell_job_with_approval`). The root crate's
    /// `handle_command` only merges CLI flags into a `CronJobPatch` before
    /// calling this; the merge logic itself is covered by the root crate's
    /// own `src/cron/mod.rs` tests.
    fn run_update(
        config: &Config,
        id: &str,
        expression: Option<&str>,
        tz: Option<&str>,
        command: Option<&str>,
        name: Option<&str>,
    ) -> Result<()> {
        if expression.is_none() && tz.is_none() && command.is_none() && name.is_none() {
            bail!(
                "At least one of --expression, --tz, --command, --name, or --allowed-tool must be provided"
            );
        }

        let schedule = if expression.is_some() || tz.is_some() {
            let existing = get_job(config, id)?;
            let (existing_expr, existing_tz) = match &existing.schedule {
                Schedule::Cron {
                    expr,
                    tz: existing_tz,
                } => (expr.clone(), existing_tz.clone()),
                _ => bail!("Cannot update expression/tz on a non-cron schedule"),
            };
            Some(Schedule::Cron {
                expr: expression.map(Into::into).unwrap_or(existing_expr),
                tz: tz.map(Into::into).or(existing_tz),
            })
        } else {
            None
        };

        let patch = CronJobPatch {
            schedule,
            command: command.map(Into::into),
            name: name.map(Into::into),
            ..CronJobPatch::default()
        };

        update_shell_job_with_approval(config, "default", id, patch, false).map(|_| ())
    }

    #[test]
    fn update_changes_command_via_handler() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = make_job(&config, "*/5 * * * *", None, "echo original");

        run_update(&config, &job.id, None, None, Some("echo updated"), None).unwrap();

        let updated = get_job(&config, &job.id).unwrap();
        assert_eq!(updated.command, "echo updated");
        assert_eq!(updated.id, job.id);
    }

    #[test]
    fn update_changes_expression_via_handler() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = make_job(&config, "*/5 * * * *", None, "echo test");

        run_update(&config, &job.id, Some("0 9 * * *"), None, None, None).unwrap();

        let updated = get_job(&config, &job.id).unwrap();
        assert_eq!(updated.expression, "0 9 * * *");
    }

    #[test]
    fn update_changes_name_via_handler() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = make_job(&config, "*/5 * * * *", None, "echo test");

        run_update(&config, &job.id, None, None, None, Some("new-name")).unwrap();

        let updated = get_job(&config, &job.id).unwrap();
        assert_eq!(updated.name.as_deref(), Some("new-name"));
    }

    #[test]
    fn update_tz_alone_sets_timezone() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = make_job(&config, "*/5 * * * *", None, "echo test");

        run_update(
            &config,
            &job.id,
            None,
            Some("America/Los_Angeles"),
            None,
            None,
        )
        .unwrap();

        let updated = get_job(&config, &job.id).unwrap();
        assert_eq!(
            updated.schedule,
            Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: Some("America/Los_Angeles".into()),
            }
        );
    }

    #[test]
    fn update_expression_preserves_existing_tz() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = make_job(
            &config,
            "*/5 * * * *",
            Some("America/Los_Angeles"),
            "echo test",
        );

        run_update(&config, &job.id, Some("0 9 * * *"), None, None, None).unwrap();

        let updated = get_job(&config, &job.id).unwrap();
        assert_eq!(
            updated.schedule,
            Schedule::Cron {
                expr: "0 9 * * *".into(),
                tz: Some("America/Los_Angeles".into()),
            }
        );
    }

    #[test]
    fn update_preserves_unchanged_fields() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_shell_job(
            &config,
            "default",
            Some("original-name".into()),
            Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "echo original",
        )
        .unwrap();

        run_update(&config, &job.id, None, None, Some("echo changed"), None).unwrap();

        let updated = get_job(&config, &job.id).unwrap();
        assert_eq!(updated.command, "echo changed");
        assert_eq!(updated.name.as_deref(), Some("original-name"));
        assert_eq!(updated.expression, "*/5 * * * *");
    }

    #[test]
    fn update_no_flags_fails() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = make_job(&config, "*/5 * * * *", None, "echo test");

        let result = run_update(&config, &job.id, None, None, None, None);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("At least one of"));
    }

    #[test]
    fn update_nonexistent_job_fails() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let result = run_update(
            &config,
            "nonexistent-id",
            None,
            None,
            Some("echo test"),
            None,
        );
        assert!(result.is_err());
    }

    #[test]
    fn update_security_allows_safe_command() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let security = SecurityPolicy::from_risk_profile(
            &neuro_config::schema::RiskProfileConfig::default(),
            &config.data_dir,
        );
        assert!(security.is_command_allowed("echo safe"));
    }

    #[test]
    fn add_shell_job_requires_explicit_approval_for_medium_risk() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config
            .risk_profiles
            .entry("default".into())
            .or_default()
            .allowed_commands = vec!["echo".into(), "touch".into()];

        let denied = add_shell_job(
            &config,
            "default",
            None,
            Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "touch cron-medium-risk",
        );
        assert!(denied.is_err());
        assert!(
            denied
                .unwrap_err()
                .to_string()
                .contains("explicit approval")
        );

        let approved = add_shell_job_with_approval(
            &config,
            "default",
            None,
            Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "touch cron-medium-risk",
            None,
            true,
        );
        assert!(approved.is_ok(), "{approved:?}");
    }

    #[test]
    fn update_requires_explicit_approval_for_medium_risk() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config
            .risk_profiles
            .entry("default".into())
            .or_default()
            .allowed_commands = vec!["echo".into(), "touch".into()];
        let job = make_job(&config, "*/5 * * * *", None, "echo original");

        let denied = update_shell_job_with_approval(
            &config,
            "default",
            &job.id,
            CronJobPatch {
                command: Some("touch cron-medium-risk-update".into()),
                ..CronJobPatch::default()
            },
            false,
        );
        assert!(denied.is_err());
        assert!(
            denied
                .unwrap_err()
                .to_string()
                .contains("explicit approval")
        );

        let approved = update_shell_job_with_approval(
            &config,
            "default",
            &job.id,
            CronJobPatch {
                command: Some("touch cron-medium-risk-update".into()),
                ..CronJobPatch::default()
            },
            true,
        )
        .unwrap();
        assert_eq!(approved.command, "touch cron-medium-risk-update");
    }

    #[test]
    fn cli_update_requires_explicit_approval_for_medium_risk() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config
            .risk_profiles
            .entry("default".into())
            .or_default()
            .allowed_commands = vec!["echo".into(), "touch".into()];
        let job = make_job(&config, "*/5 * * * *", None, "echo original");

        let result = run_update(
            &config,
            &job.id,
            None,
            None,
            Some("touch cron-cli-medium-risk"),
            None,
        );
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("explicit approval")
        );
    }

    #[test]
    fn add_once_validated_creates_one_shot_job() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let job =
            add_once_validated(&config, "default", "1h", "echo one-shot", None, false).unwrap();
        assert_eq!(job.command, "echo one-shot");
        assert!(matches!(job.schedule, Schedule::At { .. }));
    }

    #[test]
    fn add_once_validated_blocks_disallowed_command() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config
            .risk_profiles
            .entry("default".into())
            .or_default()
            .allowed_commands = vec!["echo".into()];
        config
            .risk_profiles
            .entry("default".into())
            .or_default()
            .level = crate::security::AutonomyLevel::Supervised;

        let result = add_once_validated(
            &config,
            "default",
            "1h",
            "curl https://example.com",
            None,
            false,
        );
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("blocked by security policy")
        );
    }

    #[test]
    fn add_once_at_validated_creates_one_shot_job() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let at = chrono::Utc::now() + chrono::Duration::hours(1);

        let job =
            add_once_at_validated(&config, "default", at, "echo at-shot", None, false).unwrap();
        assert_eq!(job.command, "echo at-shot");
        assert!(matches!(job.schedule, Schedule::At { .. }));
    }

    #[test]
    fn add_once_at_validated_blocks_medium_risk_without_approval() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config
            .risk_profiles
            .entry("default".into())
            .or_default()
            .allowed_commands = vec!["echo".into(), "touch".into()];
        let at = chrono::Utc::now() + chrono::Duration::hours(1);

        let denied = add_once_at_validated(&config, "default", at, "touch at-medium", None, false);
        assert!(denied.is_err());
        assert!(
            denied
                .unwrap_err()
                .to_string()
                .contains("explicit approval")
        );

        let approved = add_once_at_validated(&config, "default", at, "touch at-medium", None, true);
        assert!(approved.is_ok(), "{approved:?}");
    }

    #[test]
    fn gateway_api_path_validates_shell_command() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config
            .risk_profiles
            .entry("default".into())
            .or_default()
            .allowed_commands = vec!["echo".into()];
        config
            .risk_profiles
            .entry("default".into())
            .or_default()
            .level = crate::security::AutonomyLevel::Supervised;

        // Simulate gateway API path: add_shell_job_with_approval(approved=false)
        let result = add_shell_job_with_approval(
            &config,
            "default",
            None,
            Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "curl https://example.com",
            None,
            false,
        );
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("blocked by security policy")
        );
    }

    #[test]
    fn scheduler_path_validates_shell_command() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config
            .risk_profiles
            .entry("default".into())
            .or_default()
            .allowed_commands = vec!["echo".into()];
        config
            .risk_profiles
            .entry("default".into())
            .or_default()
            .level = crate::security::AutonomyLevel::Supervised;

        let security = SecurityPolicy::from_risk_profile(
            &neuro_config::schema::RiskProfileConfig::default(),
            &config.data_dir,
        );
        // Simulate scheduler validation path
        let runtime = crate::platform::create_runtime(&config.runtime).unwrap();
        let result = validate_shell_command_with_security(
            runtime.as_ref(),
            &security,
            "curl https://example.com",
            false,
        );
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("blocked by security policy")
        );
    }

    #[test]
    fn agent_job_creation_persists_prompt_and_type() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        add_agent_job(
            &config,
            "default",
            None,
            Schedule::Cron {
                expr: "*/15 * * * *".into(),
                tz: None,
            },
            "Check server health: disk space, memory, CPU load",
            SessionTarget::Isolated,
            None,
            None,
            false,
            None,
            true,
        )
        .unwrap();

        let jobs = list_jobs(&config).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].job_type, JobType::Agent);
        assert_eq!(
            jobs[0].prompt.as_deref(),
            Some("Check server health: disk space, memory, CPU load")
        );
    }

    #[test]
    fn agent_job_creation_bypasses_shell_security_validation() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config
            .risk_profiles
            .entry("default".into())
            .or_default()
            .allowed_commands = vec!["echo".into()];
        config
            .risk_profiles
            .entry("default".into())
            .or_default()
            .level = crate::security::AutonomyLevel::Supervised;

        // A natural language prompt would be blocked by shell security policy.
        // Routing it to an agent job skips shell validation entirely.
        let result = add_agent_job(
            &config,
            "default",
            None,
            Schedule::Cron {
                expr: "*/15 * * * *".into(),
                tz: None,
            },
            "Check server health: disk space, memory, CPU load",
            SessionTarget::Isolated,
            None,
            None,
            false,
            None,
            true,
        );
        assert!(result.is_ok());

        let jobs = list_jobs(&config).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].job_type, JobType::Agent);
    }

    #[test]
    fn agent_job_allowed_tools_persist() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        add_agent_job(
            &config,
            "default",
            None,
            Schedule::Cron {
                expr: "*/15 * * * *".into(),
                tz: None,
            },
            "Check server health",
            SessionTarget::Isolated,
            None,
            None,
            false,
            Some(vec!["file_read".into(), "web_search".into()]),
            true,
        )
        .unwrap();

        let jobs = list_jobs(&config).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(
            jobs[0].allowed_tools,
            Some(vec!["file_read".into(), "web_search".into()])
        );
    }

    #[test]
    fn update_agent_allowed_tools_persist() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let job = add_agent_job(
            &config,
            "default",
            Some("agent".into()),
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

        update_job(
            &config,
            &job.id,
            CronJobPatch {
                allowed_tools: Some(vec!["shell".into()]),
                ..CronJobPatch::default()
            },
        )
        .unwrap();

        let updated = get_job(&config, &job.id).unwrap();
        assert_eq!(updated.allowed_tools, Some(vec!["shell".into()]));
    }

    #[test]
    fn shell_job_creation_defaults_to_shell_type() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        add_shell_job(
            &config,
            "default",
            None,
            Schedule::Cron {
                expr: "*/5 * * * *".into(),
                tz: None,
            },
            "echo ok",
        )
        .unwrap();

        let jobs = list_jobs(&config).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].job_type, JobType::Shell);
        assert_eq!(jobs[0].command, "echo ok");
    }
}
