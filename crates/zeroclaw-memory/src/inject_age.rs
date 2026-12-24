//! Age gate for memory injection: keep only recalled entries stored fewer
//! than a configured number of days before the turn.

use crate::markdown::daily_note_date;
use crate::traits::MemoryEntry;
use chrono::{DateTime, Duration, Local, Utc};

/// How long before `now` an entry with the backend's `timestamp` was stored.
/// An RFC 3339 timestamp is aged to the instant; a Markdown daily note's
/// date stem is aged in whole local days, so a note dated today is 0 days
/// old. Any other timestamp has no age.
#[must_use]
pub(crate) fn stored_age(timestamp: &str, now: DateTime<Utc>) -> Option<Duration> {
    if let Ok(stored) = DateTime::parse_from_rfc3339(timestamp) {
        return Some(now.signed_duration_since(stored));
    }
    let stored = daily_note_date(timestamp)?;
    Some(
        now.with_timezone(&Local)
            .date_naive()
            .signed_duration_since(stored),
    )
}

/// Whether an entry is younger than `max_age_days` at `now`. An entry with
/// no age is not, so the gate never keeps an entry it cannot date.
fn stored_within(timestamp: &str, max_age_days: u32, now: DateTime<Utc>) -> bool {
    stored_age(timestamp, now).is_some_and(|age| age < Duration::days(i64::from(max_age_days)))
}

/// Keep only the entries stored fewer than `max_age_days` before `now`, in
/// their order, and return how many were dropped.
pub fn retain_stored_within(
    entries: &mut Vec<MemoryEntry>,
    max_age_days: u32,
    now: DateTime<Utc>,
) -> usize {
    let before = entries.len();
    entries.retain(|entry| stored_within(&entry.timestamp, max_age_days, now));
    before - entries.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::MemoryCategory;

    fn entry(key: &str, timestamp: String) -> MemoryEntry {
        MemoryEntry {
            id: key.to_string(),
            key: key.to_string(),
            content: String::new(),
            category: MemoryCategory::Core,
            timestamp,
            session_id: None,
            score: None,
            namespace: "default".to_string(),
            importance: None,
            superseded_by: None,
            kind: None,
            pinned: false,
            tenant_id: None,
            principal_id: None,
            agent_alias: None,
            agent_id: None,
        }
    }

    #[test]
    fn stored_within_counts_whole_days_and_refuses_an_unreadable_date() {
        let now = Utc::now();
        let at = |days: i64| (now - Duration::days(days)).to_rfc3339();
        assert!(stored_within(&at(0), 14, now));
        assert!(stored_within(&at(13), 14, now));
        assert!(!stored_within(&at(14), 14, now));
        assert!(!stored_within(&at(30), 14, now));
        assert!(stored_within(&at(-1), 14, now), "a future date is not old");
        assert!(!stored_within("not a date", 14, now));
        assert!(!stored_within(&at(0), 0, now), "0 days keeps nothing");
    }

    #[test]
    fn stored_within_ages_a_markdown_daily_note_by_its_local_date() {
        let now = Utc::now();
        let today = now.with_timezone(&Local).date_naive();
        let day = |days: i64| (today - Duration::days(days)).format("%Y-%m-%d");
        assert!(stored_within(&day(0).to_string(), 14, now));
        assert!(stored_within(&day(13).to_string(), 14, now));
        assert!(!stored_within(&day(14).to_string(), 14, now));
        assert!(stored_within(&format!("{}-0800", day(1)), 14, now));
        assert!(stored_within(&format!("{}_notes", day(1)), 14, now));
        assert!(!stored_within(&format!("{}_notes", day(30)), 14, now));
        assert!(
            !stored_within("MEMORY", 14, now),
            "an undated stem is refused"
        );
        assert!(!stored_within(&format!("{}x", day(0)), 14, now));
    }

    #[test]
    fn retain_stored_within_keeps_order_and_counts_what_it_drops() {
        let now = Utc::now();
        let at = |days: i64| (now - Duration::days(days)).to_rfc3339();
        let mut entries = vec![
            entry("a", at(1)),
            entry("old", at(20)),
            entry("b", at(2)),
            entry("undated", "MEMORY".to_string()),
        ];
        assert_eq!(retain_stored_within(&mut entries, 14, now), 2);
        let keys: Vec<&str> = entries.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys, ["a", "b"]);
    }
}
