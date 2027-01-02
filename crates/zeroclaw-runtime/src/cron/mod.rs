use crate::security::SecurityPolicy;
use anyhow::{Result, bail};
use std::path::Path;
use zeroclaw_api::runtime_traits::RuntimeAdapter;
use zeroclaw_config::policy::{CommandExecutionError, CommandShell, ShellTarget};
use zeroclaw_config::schema::{Config, CronShellOutputFormat};

mod port;
mod schedule;
mod store;
pub mod tools;
mod types;

pub(crate) use port::default_cron_runtime_port;

#[cfg(feature = "plugins-wasm")]
pub mod outbox;
pub mod scheduler;

pub use schedule::{
    next_run_for_schedule, normalize_expression, schedule_cron_expression, validate_schedule,
};
pub(crate) use store::{
    JobSnapshot, add_agent_job_bound, job_conversation_binding, job_snapshot_for_agent,
    list_job_snapshots_by_agent,
};
pub use store::{
    RunOutcomes, RunProvenance, add_agent_job, all_overdue_jobs, claim_job, claim_job_for_agent,
    claim_job_for_agent_with_token, clear_stale_locks, due_jobs, get_job, get_job_for_agent,
    job_not_found, list_jobs, list_jobs_by_agent, list_recent_runs, list_runs, list_runs_for_agent,
    record_last_run, record_last_run_with_status, record_run, release_job, release_job_for_token,
    remove_job, remove_job_for_agent, remove_jobs_by_agent, rename_jobs_by_agent,
    reschedule_after_run, reschedule_after_run_with_status, resolve_job_id_or_name,
    skip_missed_run, sync_declarative_jobs, update_job, update_job_for_agent,
    update_job_reassigning_owner,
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

#[cfg(test)]
pub(crate) use zeroclaw_config::cron_delivery::CRON_DELIVERY_SCHEMA_CHANNELS;
pub(crate) use zeroclaw_config::cron_delivery::cron_delivery_channel_pattern;

/// Shared inputs for creating a job. The initial enabled state is written
/// with the job so a paused job is never eligible between two writes.
pub struct NewCronJob<'a> {
    pub agent_alias: &'a str,
    pub name: Option<String>,
    pub schedule: Schedule,
    pub delivery: Option<DeliveryConfig>,
    pub enabled: bool,
}

impl<'a> NewCronJob<'a> {
    fn enabled(
        agent_alias: &'a str,
        name: Option<String>,
        schedule: Schedule,
        delivery: Option<DeliveryConfig>,
    ) -> Self {
        Self {
            agent_alias,
            name,
            schedule,
            delivery,
            enabled: true,
        }
    }

    pub fn add_agent(
        self,
        config: &Config,
        prompt: &str,
        session_target: SessionTarget,
        model: Option<String>,
        delete_after_run: bool,
        allowed_tools: Option<Vec<String>>,
        uses_memory: bool,
    ) -> Result<CronJob> {
        store::insert_agent_job(
            config,
            self,
            prompt,
            session_target,
            model,
            delete_after_run,
            allowed_tools,
            uses_memory,
            None,
        )
    }

    pub fn add_shell(
        self,
        config: &Config,
        command: &str,
        approved: bool,
        shell_output_format: CronShellOutputFormat,
    ) -> Result<CronJob> {
        self.add_shell_authorized(config, command, approved, shell_output_format, || Ok(()))
    }

    fn add_shell_authorized<G>(
        self,
        config: &Config,
        command: &str,
        approved: bool,
        shell_output_format: CronShellOutputFormat,
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<CronJob> {
        validate_shell_command(config, self.agent_alias, command, approved)?;
        store::add_shell_job_with_format(config, self, command, shell_output_format, authorize)
    }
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
    validate_shell_command_with_security(
        runtime.as_ref(),
        &security,
        command,
        approved,
        &config.data_dir,
    )
}

/// Validate a shell command using an existing `SecurityPolicy` instance.
/// Preferred when the caller already holds a `SecurityPolicy`.
/// `cwd` is the directory the job's shell starts in (the data directory), so a
/// working-directory check probes the folder the command really runs in.
///
/// This is the check made when a job is written, not run, so a POSIX command
/// is read in the grammar every POSIX shell shares. The scheduler rechecks a
/// job about to run in the grammar of the shell that will run it.
pub fn validate_shell_command_with_security(
    runtime: &dyn RuntimeAdapter,
    security: &SecurityPolicy,
    command: &str,
    approved: bool,
    cwd: &Path,
) -> Result<()> {
    security
        .validate_command_execution_for_shell_in_dir(
            command,
            approved,
            runtime.shell_dialect(),
            cwd,
        )
        .map(|_| ())
        .map_err(rejected_shell_command)
}

/// Recheck a shell job the scheduler is about to run, in the grammar of the
/// program `runtime` will resolve on the daemon's `PATH`. Nothing is built.
/// The returned grammar is the one to scan paths in and to hold the built
/// program to.
pub(crate) fn validate_shell_command_for_run(
    runtime: &dyn RuntimeAdapter,
    security: &SecurityPolicy,
    command: &str,
    approved: bool,
    cwd: &Path,
) -> Result<CommandShell> {
    let shell = security.command_shell(ShellTarget::of(runtime, None));
    security
        .validate_command_execution_in_dir(command, approved, shell, cwd)
        .map(|_| shell)
        .map_err(rejected_shell_command)
}

fn rejected_shell_command(reason: CommandExecutionError) -> anyhow::Error {
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({"reason": reason.to_string()})),
        "cron shell command rejected by security policy"
    );
    let message = crate::tools::runtime_command_error::format_command_policy_error(reason);
    anyhow::Error::msg(format!("blocked by security policy: {message}"))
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
    validate_shell_command_with_security(runtime, security, command, approved, &config.data_dir)?;
    store::add_shell_job_with_format(
        config,
        NewCronJob::enabled(agent_alias, name, schedule, delivery),
        command,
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
    NewCronJob::enabled(agent_alias, name, schedule, delivery).add_shell_authorized(
        config,
        command,
        approved,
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
    update_shell_job_with_approval_inner(config, agent_alias, job_id, patch, approved, false)
}

/// Operator entry point for `zeroclaw cron update --agent`: like
/// [`update_shell_job_with_approval`], and additionally makes `agent_alias`
/// the job's owning agent (see [`update_job_reassigning_owner`]). Agent-facing
/// tools must not call this; `cron_update` cannot change ownership.
pub fn update_shell_job_with_approval_reassigning(
    config: &Config,
    agent_alias: &str,
    job_id: &str,
    patch: CronJobPatch,
    approved: bool,
) -> Result<CronJob> {
    update_shell_job_with_approval_inner(config, agent_alias, job_id, patch, approved, true)
}

fn update_shell_job_with_approval_inner(
    config: &Config,
    agent_alias: &str,
    job_id: &str,
    patch: CronJobPatch,
    approved: bool,
    reassign: bool,
) -> Result<CronJob> {
    let patch = remap_agent_command_patch(config, job_id, patch)?;
    if let Some(command) = patch.command.as_deref() {
        let security = SecurityPolicy::for_agent(config, agent_alias)?;
        let runtime = crate::platform::create_runtime(&config.runtime)?;
        validate_shell_command_with_security(
            runtime.as_ref(),
            &security,
            command,
            approved,
            &config.data_dir,
        )?;
    }
    // `owner: None` — this is the OPERATOR entry point, used by the gateway API
    // and the CLI. Its `agent_alias` names whose risk profile validates the
    // command, which is not necessarily the job's owner: patching an agent-type
    // job's prompt is not agent-gated at all and may omit the agent entirely.
    // Scoping here would stop an operator patching a job.
    if reassign {
        update_job_reassigning_owner(config, job_id, patch, agent_alias)
    } else {
        update_job(config, job_id, patch)
    }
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
        validate_shell_command_with_security(
            runtime,
            security,
            command,
            approved,
            &config.data_dir,
        )?;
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
    let Some(at) = chrono::Utc::now().checked_add_signed(duration) else {
        anyhow::bail!("delay '{}' is too large", delay.trim());
    };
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
        "s" => chrono::Duration::try_seconds(amount),
        "m" => chrono::Duration::try_minutes(amount),
        "h" => chrono::Duration::try_hours(amount),
        "d" => chrono::Duration::try_days(amount),
        _ => anyhow::bail!("unsupported delay unit '{unit}', use s/m/h/d"),
    };
    let Some(duration) = duration else {
        anyhow::bail!("delay '{input}' is too large");
    };
    Ok(duration)
}

#[cfg(test)]
mod security_validation_tests {
    use super::*;
    use tempfile::TempDir;

    fn test_config(tmp: &TempDir) -> Config {
        let config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        config
    }

    #[test]
    fn update_security_allows_safe_command() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let security = SecurityPolicy::from_risk_profile(
            &zeroclaw_config::schema::RiskProfileConfig::default(),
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
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            &config.data_dir,
        );
        let runtime = crate::platform::create_runtime(&config.runtime).unwrap();
        // Simulate scheduler validation path
        let result = validate_shell_command_with_security(
            runtime.as_ref(),
            &security,
            "curl https://example.com",
            false,
            &config.data_dir,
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
mod delay_range_tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn parse_delay_accepts_ordinary_delays() {
        assert_eq!(parse_delay("30s").unwrap(), chrono::Duration::seconds(30));
        assert_eq!(parse_delay("5").unwrap(), chrono::Duration::minutes(5));
        assert_eq!(parse_delay("2h").unwrap(), chrono::Duration::hours(2));
        assert_eq!(parse_delay("1d").unwrap(), chrono::Duration::days(1));
    }

    #[test]
    fn parse_delay_rejects_amounts_a_duration_cannot_hold() {
        for delay in [
            "9223372036854775807s",
            "9223372036854775807",
            "9223372036854775807m",
            "9223372036854775807h",
            "9223372036854775807d",
            "9223372036854776s",
        ] {
            let error = parse_delay(delay).expect_err(delay);
            assert!(
                error.to_string().contains("too large"),
                "{delay}: unexpected error {error}"
            );
        }
    }

    #[test]
    fn once_job_whose_fire_time_is_past_the_calendar_is_an_error() {
        let tmp = TempDir::new().unwrap();
        let config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let security = SecurityPolicy::from_risk_profile(
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            &config.data_dir,
        );
        let runtime = crate::platform::create_runtime(&config.runtime).unwrap();

        // 100,000,000 days parses, but now + 273,785 years is past chrono's
        // last representable date.
        let error = add_once_validated_with_runtime(
            &config,
            runtime.as_ref(),
            &security,
            "default",
            "100000000d",
            "echo hi",
            None,
            false,
        )
        .expect_err("a fire time past the calendar must be rejected");
        assert!(
            error.to_string().contains("too large"),
            "unexpected error {error}"
        );
    }

    #[test]
    fn once_job_must_fire_at_a_time_the_store_can_read_back() {
        use chrono::{Datelike, TimeZone, Utc};

        let tmp = TempDir::new().unwrap();
        let config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let security = SecurityPolicy::from_risk_profile(
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            &config.data_dir,
        );
        let runtime = crate::platform::create_runtime(&config.runtime).unwrap();
        let add = |delay: &str| {
            add_once_validated_with_runtime(
                &config,
                runtime.as_ref(),
                &security,
                "default",
                delay,
                "echo hi",
                None,
                false,
            )
        };

        // The store's RFC 3339 text reads back up to the end of year 9999.
        // Whole days rounded up land on 1 or 2 January 10000.
        let first_unreadable = Utc.with_ymd_and_hms(10000, 1, 1, 0, 0, 0).unwrap();
        let days = (first_unreadable - Utc::now()).num_days() + 1;
        let error = add(&format!("{days}d"))
            .expect_err("a fire time the store cannot read back must be rejected");
        assert!(
            error.to_string().contains("too large"),
            "unexpected error {error}"
        );
        assert!(list_jobs(&config).unwrap().is_empty());

        // An hour before the last readable second is stored and reads back.
        let seconds = (first_unreadable - Utc::now()).num_seconds() - 3600;
        let job = add(&format!("{seconds}s")).unwrap();
        assert_eq!(job.next_run.year(), 9999);
        assert_eq!(list_jobs(&config).unwrap().len(), 1);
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
            unfurl_links: None,
            unfurl_media: None,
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
            unfurl_links: None,
            unfurl_media: None,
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
            zeroclaw_config::schema::AliasedAgentConfig {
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
