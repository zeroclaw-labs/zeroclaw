//! Cron schedule computation, job data, and the SQLite job/run store.
//!
//! Scheduling execution remains in the runtime until its admission and
//! claim-lifecycle boundaries are extracted.

mod schedule;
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
