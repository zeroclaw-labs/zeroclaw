//! One record per memory injection: which keys a turn received, with the
//! rerank endpoint's score and their age, and how many candidates each gate
//! dropped.

use crate::inject_age::stored_age;
use crate::rerank_external::{ExternalRerankOutcome, RerankFailure};
use crate::traits::MemoryEntry;
use chrono::{DateTime, Utc};

/// What one turn's memory injection did, filled in as the pipeline runs and
/// written once with [`InjectionRecord::emit`]. Keys, counts, scores and
/// ages only, never memory text, so a turn that injected nothing is told
/// apart from one that never reached injection.
#[derive(Debug)]
pub struct InjectionRecord {
    now: DateTime<Utc>,
    recalled: usize,
    dropped_too_old: usize,
    dropped_below_score_floor: usize,
    rerank_failure: Option<&'static str>,
    scores: Vec<(String, f64)>,
    injected: Vec<serde_json::Value>,
}

impl InjectionRecord {
    /// Start the record for `recalled` candidates; `now` is the instant the
    /// age gate and the recorded ages are measured from.
    #[must_use]
    pub fn new(recalled: usize, now: DateTime<Utc>) -> Self {
        Self {
            now,
            recalled,
            dropped_too_old: 0,
            dropped_below_score_floor: 0,
            rerank_failure: None,
            scores: Vec::new(),
            injected: Vec::new(),
        }
    }

    /// The instant ages are measured from.
    #[must_use]
    pub fn now(&self) -> DateTime<Utc> {
        self.now
    }

    /// Note how many candidates the age gate dropped.
    pub fn dropped_too_old(&mut self, dropped: usize) {
        self.dropped_too_old = dropped;
    }

    /// Keep the external rerank's scores, floor count and failure reason,
    /// and hand back the entries it kept.
    pub fn external_rerank(&mut self, outcome: ExternalRerankOutcome) -> Vec<MemoryEntry> {
        self.scores = outcome.scores;
        self.dropped_below_score_floor = outcome.below_floor;
        self.rerank_failure = outcome.failure.map(RerankFailure::reason);
        outcome.entries
    }

    /// Note an entry the turn received.
    pub fn injected(&mut self, entry: &MemoryEntry) {
        let score = self
            .scores
            .iter()
            .find(|(key, _)| *key == entry.key)
            .map(|(_, score)| *score);
        self.injected.push(serde_json::json!({
            "key": entry.key,
            "score": score,
            "age_days": age_in_days(&entry.timestamp, self.now),
        }));
    }

    /// Write the record at INFO. The channel comes from the surrounding
    /// attribution span, as for every other event.
    pub fn emit(&self, turn_id: &str, session_keys: &[&str]) {
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_category(::zeroclaw_log::EventCategory::Memory)
                .with_attrs(self.attrs(turn_id, session_keys)),
            "memory injection recorded"
        );
    }

    fn attrs(&self, turn_id: &str, session_keys: &[&str]) -> serde_json::Value {
        serde_json::json!({
            "turn_id": turn_id,
            "session_keys": session_keys,
            "recalled": self.recalled,
            "dropped_too_old": self.dropped_too_old,
            "dropped_below_score_floor": self.dropped_below_score_floor,
            "rerank_failure": self.rerank_failure,
            "injected": self.injected,
        })
    }
}

/// Whole days an entry has been stored at `now`, when it has an age.
fn age_in_days(timestamp: &str, now: DateTime<Utc>) -> Option<i64> {
    stored_age(timestamp, now).map(|age| age.num_days())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::MemoryCategory;
    use chrono::{Duration, Local};

    fn entry(key: &str, timestamp: String) -> MemoryEntry {
        MemoryEntry {
            id: key.to_string(),
            key: key.to_string(),
            content: "private text".to_string(),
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
    fn age_in_days_counts_whole_days_and_skips_an_unreadable_date() {
        let now = Utc::now();
        let stored = (now - Duration::hours(50)).to_rfc3339();
        assert_eq!(age_in_days(&stored, now), Some(2));
        assert_eq!(age_in_days(&now.to_rfc3339(), now), Some(0));
        assert_eq!(age_in_days("not a date", now), None);
        let today = now.with_timezone(&Local).date_naive();
        let note = (today - Duration::days(3)).format("%Y-%m-%d");
        assert_eq!(age_in_days(&format!("{note}_notes"), now), Some(3));
    }

    #[test]
    fn the_record_carries_keys_scores_ages_and_counts_but_no_text() {
        let now = Utc::now();
        let mut record = InjectionRecord::new(5, now);
        record.dropped_too_old(1);
        let kept = record.external_rerank(ExternalRerankOutcome {
            entries: vec![entry("a", (now - Duration::days(2)).to_rfc3339())],
            scores: vec![("a".to_string(), 0.75)],
            below_floor: 2,
            failure: None,
        });
        for entry in &kept {
            record.injected(entry);
        }
        record.injected(&entry("unscored", "MEMORY".to_string()));

        let attrs = record.attrs("t1", &["s1"]);
        assert_eq!(attrs["recalled"], 5);
        assert_eq!(attrs["dropped_too_old"], 1);
        assert_eq!(attrs["dropped_below_score_floor"], 2);
        assert_eq!(attrs["rerank_failure"], serde_json::Value::Null);
        assert_eq!(attrs["session_keys"], serde_json::json!(["s1"]));
        assert!(
            attrs.get("channel").is_none(),
            "channel identity comes from the span, never from attributes"
        );
        assert_eq!(
            attrs["injected"],
            serde_json::json!([
                { "key": "a", "score": 0.75, "age_days": 2 },
                { "key": "unscored", "score": null, "age_days": null },
            ])
        );
        assert!(!attrs.to_string().contains("private text"));
    }

    #[test]
    fn a_failed_rerank_is_named_by_its_reason() {
        let mut record = InjectionRecord::new(3, Utc::now());
        let kept = record.external_rerank(ExternalRerankOutcome {
            entries: Vec::new(),
            scores: Vec::new(),
            below_floor: 3,
            failure: Some(RerankFailure::Timeout),
        });
        assert!(kept.is_empty());
        assert_eq!(record.attrs("t", &[])["rerank_failure"], "timeout");
    }
}
