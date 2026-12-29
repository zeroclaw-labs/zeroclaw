use crate::cron::Schedule;

use anyhow::{Context, Result};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use cron::Schedule as CronExprSchedule;
use std::str::FromStr;
pub use zeroclaw_infra::cron_expr::normalize_expression;

/// The next time a job on `schedule` fires, counting from `from`.
///
/// Every write of a job's `next_run` takes its value from here, so a fire
/// time the cron store could not read back is refused here, before any insert
/// or update.
pub fn next_run_for_schedule(schedule: &Schedule, from: DateTime<Utc>) -> Result<DateTime<Utc>> {
    storable_fire_time(next_fire_time(schedule, from)?)
}

/// `at`, if the cron store can write it as a fire time and read it back.
///
/// The store keeps fire times as RFC 3339 text and also compares that text in
/// SQL. chrono writes a year past 9999 with a sign
/// (`+10000-01-01T00:00:00+00:00`), which RFC 3339 has no form for: the
/// store's reader rejects it, so the insert would succeed and leave a row that
/// no read can load.
fn storable_fire_time(at: DateTime<Utc>) -> Result<DateTime<Utc>> {
    let stored = at.to_rfc3339();
    if DateTime::parse_from_rfc3339(&stored).is_ok_and(|read_back| read_back == at) {
        return Ok(at);
    }
    anyhow::bail!(
        "Invalid schedule: delay is too large; fire time {stored} is past \
         9999-12-31T23:59:59Z, the last the cron store can hold"
    )
}

fn next_fire_time(schedule: &Schedule, from: DateTime<Utc>) -> Result<DateTime<Utc>> {
    match schedule {
        Schedule::Cron { expr, tz } => {
            let normalized = normalize_expression(expr)?;
            let cron = CronExprSchedule::from_str(&normalized)
                .with_context(|| format!("Invalid cron expression: {expr}"))?;

            if let Some(tz_name) = tz {
                let timezone = chrono_tz::Tz::from_str(tz_name)
                    .with_context(|| format!("Invalid IANA timezone: {tz_name}"))?;
                let localized_from = from.with_timezone(&timezone);
                let next_local = cron.after(&localized_from).next().ok_or_else(|| {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({"expr": expr})),
                        "cron schedule: no future occurrence for expression"
                    );
                    anyhow::Error::msg(format!("No future occurrence for expression: {expr}"))
                })?;
                Ok(next_local.with_timezone(&Utc))
            } else {
                // Default to OS local timezone so schedules match user
                // expectations instead of always using UTC.
                let local_from = from.with_timezone(&chrono::Local);
                let next_local = cron.after(&local_from).next().ok_or_else(|| {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({"expr": expr})),
                        "cron schedule: no future occurrence for expression"
                    );
                    anyhow::Error::msg(format!("No future occurrence for expression: {expr}"))
                })?;
                Ok(next_local.with_timezone(&Utc))
            }
        }
        Schedule::At { at } => Ok(*at),
        Schedule::Every { every_ms } => {
            if *every_ms == 0 {
                anyhow::bail!("Invalid schedule: every_ms must be > 0");
            }
            let ms = i64::try_from(*every_ms).context("every_ms is too large")?;
            let delta = ChronoDuration::milliseconds(ms);
            from.checked_add_signed(delta).ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"every_ms": *every_ms})),
                    "cron schedule: every_ms overflowed DateTime arithmetic"
                );
                anyhow::Error::msg("every_ms overflowed DateTime")
            })
        }
    }
}

pub fn validate_schedule(schedule: &Schedule, now: DateTime<Utc>) -> Result<()> {
    match schedule {
        Schedule::Cron { expr, .. } => {
            let _ = normalize_expression(expr)?;
            let _ = next_run_for_schedule(schedule, now)?;
            Ok(())
        }
        Schedule::At { at } => {
            if *at <= now {
                anyhow::bail!(
                    "Invalid schedule: 'at' must be in the future \
                     (now_utc={}, now_local={}, at_utc={}, at_local={}, delta_seconds={})",
                    now.to_rfc3339(),
                    now.with_timezone(&chrono::Local).to_rfc3339(),
                    at.to_rfc3339(),
                    at.with_timezone(&chrono::Local).to_rfc3339(),
                    (*at - now).num_seconds()
                );
            }
            Ok(())
        }
        Schedule::Every { every_ms } => {
            if *every_ms == 0 {
                anyhow::bail!("Invalid schedule: every_ms must be > 0");
            }
            Ok(())
        }
    }
}

pub fn schedule_cron_expression(schedule: &Schedule) -> Option<String> {
    match schedule {
        Schedule::Cron { expr, .. } => Some(expr.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Datelike, Offset, TimeZone};

    #[test]
    fn chronology_baseline_named_timezone_transitions_and_exact_boundaries() {
        let cases = [
            // The nonexistent 02:30 is skipped.
            (
                "30 2 * * *",
                "America/New_York",
                "2025-03-09T06:00:00Z",
                "2025-03-10T06:30:00Z",
            ),
            // A fresh search before the fold picks the earlier 01:30.
            (
                "30 1 * * *",
                "America/New_York",
                "2025-11-02T04:00:00Z",
                "2025-11-02T05:30:00Z",
            ),
            // A new scheduler call at that instant advances past the local
            // minute. It does not retain the cron iterator's second occurrence.
            (
                "30 1 * * *",
                "America/New_York",
                "2025-11-02T05:30:00Z",
                "2025-11-03T06:30:00Z",
            ),
            (
                "0 9 * * *",
                "UTC",
                "2025-01-01T09:00:00Z",
                "2025-01-02T09:00:00Z",
            ),
            (
                "0 9 * * *",
                "Asia/Kathmandu",
                "2025-01-01T03:14:59Z",
                "2025-01-01T03:15:00Z",
            ),
        ];
        for (expr, tz, from, expected) in cases {
            let schedule = Schedule::Cron {
                expr: expr.into(),
                tz: Some(tz.into()),
            };
            let from = from.parse::<DateTime<Utc>>().unwrap();
            assert_eq!(
                next_run_for_schedule(&schedule, from).unwrap(),
                expected.parse::<DateTime<Utc>>().unwrap(),
                "{expr} in {tz} after {from}"
            );
        }
    }

    #[test]
    fn next_run_for_schedule_supports_every_and_at() {
        let now = Utc::now();
        let every = Schedule::Every { every_ms: 60_000 };
        let next = next_run_for_schedule(&every, now).unwrap();
        assert!(next > now);

        let at = now + ChronoDuration::minutes(10);
        let at_schedule = Schedule::At { at };
        let next_at = next_run_for_schedule(&at_schedule, now).unwrap();
        assert_eq!(next_at, at);
    }

    #[test]
    fn next_run_for_schedule_supports_timezone() {
        let from = Utc.with_ymd_and_hms(2026, 2, 16, 0, 0, 0).unwrap();
        let schedule = Schedule::Cron {
            expr: "0 9 * * *".into(),
            tz: Some("America/Los_Angeles".into()),
        };

        let next = next_run_for_schedule(&schedule, from).unwrap();
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 2, 16, 17, 0, 0).unwrap());
    }

    #[test]
    fn weekday_1_5_schedules_monday_through_friday() {
        // 2026-02-16 is a Monday. With "0 9 * * 1-5" (Mon-Fri at 09:00 UTC),
        // the next run from Sunday 2026-02-15 should be Monday 2026-02-16.
        let sunday = Utc.with_ymd_and_hms(2026, 2, 15, 0, 0, 0).unwrap();
        let schedule = Schedule::Cron {
            expr: "0 9 * * 1-5".into(),
            tz: Some("UTC".into()),
        };
        let next = next_run_for_schedule(&schedule, sunday).unwrap();
        // Should be Monday 2026-02-16 at 09:00 UTC (weekday = Mon)
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 2, 16, 9, 0, 0).unwrap());
        assert_eq!(next.weekday(), chrono::Weekday::Mon);
    }

    #[test]
    fn weekday_1_5_does_not_fire_on_saturday_or_sunday() {
        // From Friday evening, next run should skip Sat/Sun → Monday
        let friday_evening = Utc.with_ymd_and_hms(2026, 2, 20, 18, 0, 0).unwrap();
        let schedule = Schedule::Cron {
            expr: "0 9 * * 1-5".into(),
            tz: Some("UTC".into()),
        };
        let next = next_run_for_schedule(&schedule, friday_evening).unwrap();
        // Should be Monday 2026-02-23 at 09:00 UTC
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 2, 23, 9, 0, 0).unwrap());
        assert_eq!(next.weekday(), chrono::Weekday::Mon);
    }

    #[test]
    fn weekday_0_means_sunday() {
        // "0 10 * * 0" should fire on Sunday only
        let monday = Utc.with_ymd_and_hms(2026, 2, 16, 0, 0, 0).unwrap();
        let schedule = Schedule::Cron {
            expr: "0 10 * * 0".into(),
            tz: Some("UTC".into()),
        };
        let next = next_run_for_schedule(&schedule, monday).unwrap();
        assert_eq!(next.weekday(), chrono::Weekday::Sun);
    }

    #[test]
    fn weekday_7_means_sunday() {
        // "0 10 * * 7" should also fire on Sunday (alias)
        let monday = Utc.with_ymd_and_hms(2026, 2, 16, 0, 0, 0).unwrap();
        let schedule = Schedule::Cron {
            expr: "0 10 * * 7".into(),
            tz: Some("UTC".into()),
        };
        let next = next_run_for_schedule(&schedule, monday).unwrap();
        assert_eq!(next.weekday(), chrono::Weekday::Sun);
    }

    #[test]
    fn weekend_range_6_7_fires_sat_and_sun() {
        // `6-7` is the standard-crontab weekend range (Sat,Sun). Before the
        // Sunday-alias fix it normalized to the non-ascending `7-1`, which
        // cron 0.15 rejects, so this would have errored (and the `.unwrap()`
        // below would panic) instead of producing the next weekend run.
        let monday = Utc.with_ymd_and_hms(2026, 2, 16, 0, 0, 0).unwrap();
        let schedule = Schedule::Cron {
            expr: "0 10 * * 6-7".into(),
            tz: Some("UTC".into()),
        };

        // First run is Saturday 2026-02-21 at 10:00 UTC.
        let saturday = next_run_for_schedule(&schedule, monday).unwrap();
        assert_eq!(
            saturday,
            Utc.with_ymd_and_hms(2026, 2, 21, 10, 0, 0).unwrap()
        );
        assert_eq!(saturday.weekday(), chrono::Weekday::Sat);

        // The following run is the very next day, Sunday 2026-02-22.
        let sunday = next_run_for_schedule(&schedule, saturday).unwrap();
        assert_eq!(sunday, Utc.with_ymd_and_hms(2026, 2, 22, 10, 0, 0).unwrap());
        assert_eq!(sunday.weekday(), chrono::Weekday::Sun);
    }

    #[test]
    fn stepped_full_week_sunday_alias_range_fires_every_other_day() {
        let monday = Utc.with_ymd_and_hms(2026, 2, 16, 0, 0, 0).unwrap();
        let schedule = Schedule::Cron {
            expr: "0 10 * * 0-7/2".into(),
            tz: Some("UTC".into()),
        };

        let next = next_run_for_schedule(&schedule, monday).unwrap();
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 2, 17, 10, 0, 0).unwrap());
        assert_eq!(next.weekday(), chrono::Weekday::Tue);
    }

    #[test]
    fn no_tz_defaults_to_local_timezone() {
        let from = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let schedule_no_tz = Schedule::Cron {
            expr: "0 9 * * *".into(),
            tz: None,
        };
        let schedule_utc = Schedule::Cron {
            expr: "0 9 * * *".into(),
            tz: Some("UTC".into()),
        };
        let next_local = next_run_for_schedule(&schedule_no_tz, from).unwrap();
        let next_utc = next_run_for_schedule(&schedule_utc, from).unwrap();
        assert!(next_local > from);
        assert!(next_utc > from);
        let local_offset = chrono::Local::now().offset().fix().local_minus_utc();
        if local_offset == 0 {
            assert_eq!(next_local, next_utc);
        } else {
            assert_ne!(next_local, next_utc);
        }
    }

    /// The last instant whose stored RFC 3339 text the store reads back.
    fn last_storable_fire_time() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(9999, 12, 31, 23, 59, 59).unwrap()
            + ChronoDuration::nanoseconds(999_999_999)
    }

    #[test]
    fn next_run_accepts_the_last_fire_time_the_store_reads_back() {
        let at = last_storable_fire_time();
        assert_eq!(DateTime::parse_from_rfc3339(&at.to_rfc3339()).unwrap(), at);

        let next = next_run_for_schedule(&Schedule::At { at }, Utc::now()).unwrap();
        assert_eq!(next, at);
    }

    #[test]
    fn next_run_rejects_the_first_fire_time_the_store_cannot_read_back() {
        let now = Utc::now();
        let first = last_storable_fire_time() + ChronoDuration::nanoseconds(1);
        assert_eq!(first, Utc.with_ymd_and_hms(10000, 1, 1, 0, 0, 0).unwrap());
        let stored = first.to_rfc3339();
        assert!(DateTime::parse_from_rfc3339(&stored).is_err(), "{stored}");

        let error = next_run_for_schedule(&Schedule::At { at: first }, now).unwrap_err();
        assert!(error.to_string().contains("too large"), "{error}");

        // An interval whose next run lands there is refused the same way.
        let every_ms = u64::try_from((first - now).num_milliseconds()).unwrap() + 1;
        let error = next_run_for_schedule(&Schedule::Every { every_ms }, now).unwrap_err();
        assert!(error.to_string().contains("too large"), "{error}");
    }
}
