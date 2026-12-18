//! The extracted schedule API must retain the runtime's serialized contract.
use chrono::{TimeZone, Utc};
use zeroclaw_cron::{JobType, Schedule, next_run_for_schedule};

#[test]
fn serialized_schedule_round_trip_and_next_run() {
    let schedule: Schedule =
        serde_json::from_str(r#"{"kind":"cron","expr":"0 9 * * 1-5","tz":"UTC"}"#).unwrap();
    let from = Utc.with_ymd_and_hms(2026, 2, 16, 8, 0, 0).unwrap();
    assert_eq!(
        next_run_for_schedule(&schedule, from).unwrap(),
        Utc.with_ymd_and_hms(2026, 2, 16, 9, 0, 0).unwrap()
    );
    assert_eq!(
        serde_json::to_value(schedule).unwrap(),
        serde_json::json!({"kind":"cron", "expr":"0 9 * * 1-5", "tz":"UTC"})
    );
}

#[test]
fn job_type_sql_conversion_remains_strict() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    let kind: JobType = conn
        .query_row("SELECT 'agent'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(kind, JobType::Agent);
    assert!(
        conn.query_row("SELECT 'unknown'", [], |row| row.get::<_, JobType>(0))
            .is_err()
    );
}
