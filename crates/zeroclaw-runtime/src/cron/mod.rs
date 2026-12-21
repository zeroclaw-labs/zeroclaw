use crate::security::SecurityPolicy;
use anyhow::{Result, bail};
use std::collections::HashMap;
use zeroclaw_api::runtime_traits::RuntimeAdapter;
use zeroclaw_config::multi_agent::PeerGroupConfig;
use zeroclaw_config::policy::{CommandShell, ShellTarget};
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
pub use store::{
    RunOutcomes, RunProvenance, add_agent_job, all_overdue_jobs, claim_job, claim_job_for_agent,
    claim_job_for_agent_with_token, clear_stale_locks, due_jobs, get_job, get_job_for_agent,
    job_not_found, list_jobs, list_jobs_by_agent, list_runs, list_runs_for_agent, record_last_run,
    record_last_run_with_status, record_run, release_job, release_job_for_token, remove_job,
    remove_job_for_agent, remove_jobs_by_agent, rename_jobs_by_agent, reschedule_after_run,
    reschedule_after_run_with_status, resolve_job_id_or_name, skip_missed_run,
    sync_declarative_jobs, update_job, update_job_for_agent, update_job_reassigning_owner,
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
/// Preferred when the caller already holds a `SecurityPolicy`.
///
/// This is the check made when a job is written, not run, so a POSIX command
/// is read in the grammar every POSIX shell shares. The scheduler rechecks a
/// job about to run in the grammar of the shell that will run it.
pub fn validate_shell_command_with_security(
    runtime: &dyn RuntimeAdapter,
    security: &SecurityPolicy,
    command: &str,
    approved: bool,
) -> Result<()> {
    security
        .validate_command_execution_for_shell(command, approved, runtime.shell_dialect())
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
) -> Result<CommandShell> {
    let shell = security.command_shell(ShellTarget::of(runtime, None));
    security
        .validate_command_execution_in(command, approved, shell)
        .map(|_| shell)
        .map_err(rejected_shell_command)
}

fn rejected_shell_command(reason: String) -> anyhow::Error {
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({"reason": reason.to_string()})),
        "cron shell command rejected by security policy"
    );
    anyhow::Error::msg(format!("blocked by security policy: {reason}"))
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

pub use crate::ports::cron::{DeliveryOrigin, TURN_DELIVERY_ORIGIN, current_delivery_origin};

/// Reject an `announce` delivery that reaches further than the agent could
/// with `send_via`. `to` must be the conversation the turn is serving, or an
/// `external_peers` entry (minus `ignore`) of a peer group the agent belongs
/// to that covers `channel`. `peer_groups` is the agent's own groups.
///
/// A bare delivery channel resolves to whichever instance of the type is
/// active when the job runs, so only a bare-type group covers it; an
/// alias-scoped group needs the alias named explicitly. Recipients are
/// compared exactly, as delivery forwards them: Matrix room IDs are
/// case-sensitive.
///
/// Applies to agent-authored jobs only (`cron_add` / `cron_update`). Operator
/// paths (CLI, gateway API, declarative config) are not scoped to an agent's
/// peer groups and keep using [`validate_delivery_config`] alone. Missing
/// fields are left for that function to report.
pub(crate) fn validate_agent_delivery_scope(
    peer_groups: &HashMap<String, PeerGroupConfig>,
    origin: Option<&DeliveryOrigin>,
    delivery: Option<&DeliveryConfig>,
) -> Result<()> {
    let Some(delivery) = delivery else {
        return Ok(());
    };
    if !delivery.mode.eq_ignore_ascii_case("announce") {
        return Ok(());
    }
    let (Some(channel), Some(to)) = (
        delivery
            .channel
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty()),
        delivery
            .to
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty()),
    ) else {
        return Ok(());
    };

    if origin.is_some_and(|origin| {
        origin.to == to
            && origin.channel == channel
            && origin
                .thread_id
                .as_deref()
                .is_none_or(|thread| delivery.thread_id.as_deref() == Some(thread))
    }) {
        return Ok(());
    }

    let reachable = peer_groups.values().any(|pg| {
        zeroclaw_tools::send_via::peer_group_covers_channel(&pg.channel, channel)
            && pg
                .external_peers
                .iter()
                .any(|peer| peer.as_str().trim() == to)
            && !pg.ignore.iter().any(|peer| peer.as_str().trim() == to)
    });
    if !reachable {
        bail!(
            "{}",
            crate::i18n::get_required_cli_string_with_args(
                "cli-cron-delivery-out-of-scope",
                &[("to", to), ("channel", channel)]
            )
        );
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
        validate_shell_command_with_security(runtime.as_ref(), &security, command, approved)?;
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
mod delivery_scope_tests {
    use super::*;
    use zeroclaw_config::multi_agent::{AgentAlias, PeerUsername};

    fn group(channel: &str, peers: &[&str], ignore: &[&str]) -> PeerGroupConfig {
        PeerGroupConfig {
            channel: channel.into(),
            agents: vec![AgentAlias::new("agent")],
            external_peers: peers.iter().map(|p| PeerUsername::new(*p)).collect(),
            ignore: ignore.iter().map(|p| PeerUsername::new(*p)).collect(),
            ..PeerGroupConfig::default()
        }
    }

    fn groups(entries: Vec<PeerGroupConfig>) -> HashMap<String, PeerGroupConfig> {
        entries
            .into_iter()
            .enumerate()
            .map(|(i, pg)| (format!("group{i}"), pg))
            .collect()
    }

    fn announce(channel: &str, to: &str) -> DeliveryConfig {
        DeliveryConfig {
            mode: "announce".into(),
            channel: Some(channel.into()),
            to: Some(to.into()),
            thread_id: None,
            best_effort: true,
        }
    }

    fn check(
        peer_groups: &HashMap<String, PeerGroupConfig>,
        origin: Option<&DeliveryOrigin>,
        delivery: &DeliveryConfig,
    ) -> Result<()> {
        validate_agent_delivery_scope(peer_groups, origin, Some(delivery))
    }

    #[test]
    fn rejects_recipient_outside_every_peer_group() {
        let pgs = groups(vec![group("email", &["ops@example.test"], &[])]);
        let err = check(
            &pgs,
            None,
            &announce("email.default", "anyone@example.test"),
        )
        .expect_err("recipient outside the peer groups must be rejected");
        assert!(err.to_string().contains("anyone@example.test"), "{err}");
    }

    #[test]
    fn rejects_when_agent_has_no_peer_groups() {
        let err = check(&HashMap::new(), None, &announce("discord", "1234567890"))
            .expect_err("no peer groups means no reachable recipient");
        assert!(err.to_string().contains("1234567890"), "{err}");
    }

    #[test]
    fn accepts_external_peer_on_dotted_and_bare_group_channels() {
        let dotted = groups(vec![group("email.default", &["ops@example.test"], &[])]);
        check(
            &dotted,
            None,
            &announce("email.default", "ops@example.test"),
        )
        .expect("exact alias group reaches its alias");

        let bare = groups(vec![group("email", &["ops@example.test"], &[])]);
        check(&bare, None, &announce("email.work", "ops@example.test"))
            .expect("bare-type group covers every alias");
        check(&bare, None, &announce("email", "ops@example.test"))
            .expect("bare-type group covers the bare delivery channel");
    }

    #[test]
    fn rejects_peer_of_a_group_on_a_different_channel() {
        let pgs = groups(vec![group("telegram.work", &["alice"], &[])]);
        check(&pgs, None, &announce("telegram.work", "alice")).expect("same alias");
        check(&pgs, None, &announce("telegram.other", "alice"))
            .expect_err("a group scoped to one alias does not reach another alias");
        check(&pgs, None, &announce("discord", "alice"))
            .expect_err("a group does not reach a different channel type");
    }

    #[test]
    fn bare_channel_does_not_inherit_an_alias_scoped_group() {
        // With `email.work` disabled, the registry gives the bare `email` key
        // to `email.personal`, an account the group does not cover.
        let pgs = groups(vec![group("email.work", &["ops@example.test"], &[])]);
        check(&pgs, None, &announce("email", "ops@example.test"))
            .expect_err("a bare channel may resolve to an instance the group does not cover");
        check(&pgs, None, &announce("email.work", "ops@example.test"))
            .expect("naming the covered instance is accepted");
    }

    #[test]
    fn recipient_match_is_exact() {
        let pgs = groups(vec![group("matrix", &["!AbC:example.test"], &[])]);
        check(&pgs, None, &announce("matrix", "!AbC:example.test")).expect("listed room");
        check(&pgs, None, &announce("matrix", "!abc:example.test"))
            .expect_err("room IDs are case-sensitive; this is a different room");

        let pgs = groups(vec![group("telegram", &["@alice"], &[])]);
        check(&pgs, None, &announce("telegram", "alice"))
            .expect_err("delivery forwards `to` verbatim, so the spelling must match");
    }

    #[test]
    fn ignore_list_subtracts_a_peer() {
        let pgs = groups(vec![group("telegram", &["alice"], &["alice"])]);
        check(&pgs, None, &announce("telegram", "alice"))
            .expect_err("an ignored peer is not a reachable recipient");

        let pgs = groups(vec![group(
            "matrix",
            &["!AbC:example.test", "!abc:example.test"],
            &["!abc:example.test"],
        )]);
        check(&pgs, None, &announce("matrix", "!AbC:example.test"))
            .expect("ignoring one room does not ignore a room differing only in case");
        check(&pgs, None, &announce("matrix", "!abc:example.test"))
            .expect_err("the ignored room is refused");
    }

    #[test]
    fn ignore_in_one_group_does_not_block_another_group_that_lists_the_peer() {
        let pgs = groups(vec![
            group("telegram", &["alice"], &["alice"]),
            group("telegram.work", &["alice"], &[]),
        ]);
        check(&pgs, None, &announce("telegram.work", "alice")).expect("second group allows it");
    }

    #[test]
    fn originating_conversation_is_allowed_without_a_peer_group_entry() {
        let origin = DeliveryOrigin {
            channel: "telegram.work".into(),
            to: "-100123".into(),
            thread_id: None,
        };
        let delivery = announce("telegram.work", "-100123");
        check(&HashMap::new(), Some(&origin), &delivery)
            .expect("the conversation the turn serves is the default target");
        let unaliased = DeliveryOrigin {
            channel: "telegram".into(),
            ..origin
        };
        check(
            &HashMap::new(),
            Some(&unaliased),
            &announce("telegram", "-100123"),
        )
        .expect("an unaliased channel uses its bare registry key");
    }

    #[test]
    fn origin_does_not_widen_to_another_recipient_or_channel_type() {
        let origin = DeliveryOrigin {
            channel: "telegram.work".into(),
            to: "-100123".into(),
            thread_id: None,
        };
        check(
            &HashMap::new(),
            Some(&origin),
            &announce("telegram.work", "-100999"),
        )
        .expect_err("a different recipient is not the origin");
        check(
            &HashMap::new(),
            Some(&origin),
            &announce("discord", "-100123"),
        )
        .expect_err("the same id on another channel type is not the origin");
    }

    #[test]
    fn webhook_origin_requires_the_same_instance_sender_and_thread() {
        let origin = DeliveryOrigin {
            channel: "webhook.work".into(),
            to: "alice".into(),
            thread_id: Some("thread-1".into()),
        };
        let delivery = DeliveryConfig {
            thread_id: origin.thread_id.clone(),
            ..announce("webhook.work", "alice")
        };
        let groups = HashMap::new();
        check(&groups, Some(&origin), &delivery).expect("same webhook conversation");
        let other_thread = DeliveryConfig {
            thread_id: Some("thread-2".into()),
            ..delivery
        };
        check(&groups, Some(&origin), &other_thread).expect_err("different webhook thread");
    }

    #[test]
    fn delivery_none_and_absent_are_not_scoped() {
        let none = DeliveryConfig::default();
        check(&HashMap::new(), None, &none).expect("mode none delivers nothing");
        validate_agent_delivery_scope(&HashMap::new(), None, None).expect("no delivery");
    }

    #[test]
    fn missing_fields_are_left_to_validate_delivery_config() {
        let missing_to = DeliveryConfig {
            to: None,
            ..announce("discord", "x")
        };
        check(&HashMap::new(), None, &missing_to).expect("reported by validate_delivery_config");
        assert!(validate_delivery_config(Some(&missing_to)).is_err());
    }

    #[tokio::test]
    async fn delivery_origin_is_visible_only_inside_its_scope() {
        assert_eq!(current_delivery_origin(), None);
        let origin = DeliveryOrigin {
            channel: "slack".into(),
            to: "C0123".into(),
            thread_id: None,
        };
        let seen = TURN_DELIVERY_ORIGIN
            .scope(Some(origin.clone()), async { current_delivery_origin() })
            .await;
        assert_eq!(seen, Some(origin));
        assert_eq!(current_delivery_origin(), None);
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
