//! Compatibility paths and the extracted cron crate must share the same types.
use chrono::{TimeZone, Utc};
use zeroclaw_runtime::cron;

#[test]
fn runtime_schedule_reexport_is_the_cron_crate_type() {
    let schedule: cron::Schedule = zeroclaw_cron::Schedule::Cron {
        expr: "0 9 * * 1-5".into(),
        tz: Some("UTC".into()),
    };
    let from = Utc.with_ymd_and_hms(2026, 2, 16, 8, 0, 0).unwrap();
    assert_eq!(
        cron::next_run_for_schedule(&schedule, from).unwrap(),
        zeroclaw_cron::next_run_for_schedule(&schedule, from).unwrap()
    );
    let _: zeroclaw_cron::JobType = cron::JobType::Agent;
}
