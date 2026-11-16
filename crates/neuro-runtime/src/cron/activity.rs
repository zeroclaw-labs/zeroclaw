//! Last inbound user message per chat, for `Schedule::AfterLastMessage`.
//!
//! Channels call [`record_inbound`] for every real user message; the scheduler
//! asks [`idle_ready`] each poll whether a job's chat has been quiet long
//! enough. In-memory only: after a daemon restart a chat is "unknown" until
//! its next user message, so no job fires on stale pre-restart state.

use super::{CronJob, Schedule};
use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::LazyLock;

static LAST_INBOUND: LazyLock<Mutex<HashMap<(String, String), DateTime<Utc>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Chat id without a thread suffix (`123:45` -> `123`).
fn base_target(target: &str) -> &str {
    target.split(':').next().unwrap_or(target)
}

fn key(channel: &str, target: &str) -> (String, String) {
    (
        channel
            .split('.')
            .next()
            .unwrap_or(channel)
            .to_ascii_lowercase(),
        base_target(target).to_string(),
    )
}

pub fn record_inbound(channel: &str, target: &str) {
    record_inbound_at(channel, target, Utc::now());
}

fn record_inbound_at(channel: &str, target: &str, at: DateTime<Utc>) {
    LAST_INBOUND.lock().insert(key(channel, target), at);
}

pub fn last_inbound(channel: &str, target: &str) -> Option<DateTime<Utc>> {
    LAST_INBOUND.lock().get(&key(channel, target)).copied()
}

/// Whether an `AfterLastMessage` job should run now: the chat is known, quiet
/// for at least `idle_minutes`, and the job has not already run since that
/// last message. Non-`AfterLastMessage` jobs are always ready.
pub fn idle_ready(job: &CronJob, now: DateTime<Utc>) -> bool {
    let Schedule::AfterLastMessage { idle_minutes } = &job.schedule else {
        return true;
    };
    let (Some(channel), Some(to)) = (job.delivery.channel.as_deref(), job.delivery.to.as_deref())
    else {
        return false;
    };
    let Some(last) = last_inbound(channel, to) else {
        return false;
    };
    let Ok(idle) = i64::try_from(*idle_minutes) else {
        return false;
    };
    if now - last < Duration::minutes(idle) {
        return false;
    }
    job.last_run.is_none_or(|ran| ran < last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cron::{DeliveryConfig, JobType, SessionTarget};

    fn job(idle_minutes: u64, last_run: Option<DateTime<Utc>>) -> CronJob {
        CronJob {
            id: "j".into(),
            expression: String::new(),
            schedule: Schedule::AfterLastMessage { idle_minutes },
            command: String::new(),
            prompt: Some("p".into()),
            name: None,
            job_type: JobType::Agent,
            session_target: SessionTarget::Isolated,
            model: None,
            agent_alias: "a".into(),
            enabled: true,
            delivery: DeliveryConfig {
                mode: "announce".into(),
                channel: Some("telegram".into()),
                to: Some("chat-activity-test".into()),
                thread_id: None,
                best_effort: true,
            },
            delete_after_run: false,
            allowed_tools: None,
            uses_memory: true,
            shell_output_format: Default::default(),
            source: "imperative".into(),
            created_at: Utc::now(),
            next_run: Utc::now(),
            last_run,
            last_status: None,
            last_output: None,
        }
    }

    #[test]
    fn fires_once_after_idle_then_rearms_on_next_message() {
        let t0 = Utc::now();
        record_inbound_at("telegram.bot", "chat-activity-test:7", t0);
        assert!(!idle_ready(&job(30, None), t0 + Duration::minutes(29)));
        assert!(idle_ready(&job(30, None), t0 + Duration::minutes(30)));
        // Already ran since that message -> quiet until the user writes again.
        let ran = Some(t0 + Duration::minutes(31));
        assert!(!idle_ready(&job(30, ran), t0 + Duration::minutes(90)));
        record_inbound_at(
            "telegram",
            "chat-activity-test",
            t0 + Duration::minutes(100),
        );
        assert!(idle_ready(&job(30, ran), t0 + Duration::minutes(131)));
    }

    #[test]
    fn unknown_chat_never_fires() {
        let mut j = job(1, None);
        j.delivery.to = Some("never-seen-chat".into());
        assert!(!idle_ready(&j, Utc::now() + Duration::days(1)));
    }
}
