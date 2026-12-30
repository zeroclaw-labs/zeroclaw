//! Cron scheduling, job lifecycle, execution, and agent-facing tools.
//!
//! Agent admission and capability construction remain owned by the kernel.

pub(crate) use zeroclaw_i18n as i18n;
pub(crate) use zeroclaw_infra::health;
#[cfg(test)]
pub(crate) use zeroclaw_kernel::LiveConfigAuthority;
pub(crate) use zeroclaw_kernel::agent;
pub(crate) use zeroclaw_kernel::{
    announcement, composition, live_config_authority, platform, ports, security,
};
pub mod cron;
mod port;
mod precondition;
mod schedule;
pub mod scheduler;
pub mod tools;
mod types;

#[cfg(feature = "plugins-wasm")]
pub mod outbox;
pub mod store;

pub use schedule::{
    next_run_for_schedule, normalize_expression, schedule_cron_expression, validate_schedule,
};
pub use types::{
    CronJob, CronJobPatch, CronRun, DeliveryConfig, JobType, Schedule, SessionTarget,
    deserialize_maybe_stringified,
};

pub fn validate_delivery_config(delivery: Option<&DeliveryConfig>) -> anyhow::Result<()> {
    let Some(delivery) = delivery else {
        return Ok(());
    };

    if delivery.mode.eq_ignore_ascii_case("none") {
        return Ok(());
    }
    if !delivery.mode.eq_ignore_ascii_case("announce") {
        anyhow::bail!("unsupported delivery mode: {}", delivery.mode);
    }

    let channel = delivery.channel.as_deref().map(str::trim);
    if channel.filter(|value| !value.is_empty()).is_none() {
        anyhow::bail!("delivery.channel is required for announce mode");
    }

    let has_target = delivery
        .to
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    if !has_target {
        anyhow::bail!("delivery.to is required for announce mode");
    }

    Ok(())
}
