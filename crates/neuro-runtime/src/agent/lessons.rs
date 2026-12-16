//! Tool lessons: remember how a tool call was fixed, so the next turn gets it
//! right the first time.
//!
//! A *lesson* is born only from an observed correction inside one turn: a call
//! to tool X failed with a usage-shaped error, and a later call to the same
//! tool with different arguments succeeded. Transient failures (timeouts,
//! network, rate limits, denied approvals) never become lessons, and an
//! identical retry that succeeds is a flake, not a correction.
//!
//! Lessons are ordinary memory entries in the `lesson` category, written
//! through the turn's agent-scoped memory handle (so an agent only reads its
//! own, plus whatever siblings it is explicitly granted). They stay small on
//! purpose: one entry per `(tool, error class)`, a repeat bumps a counter
//! instead of adding a row, and the set is capped. Distillation is
//! deterministic — no extra model call — and goes through the credential
//! scrubber, with secret-looking argument names dropped entirely.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use neuro_memory::{Memory, MemoryCategory, MemoryEntry};
use serde_json::Value;

/// Memory category name for lessons.
pub const LESSON_CATEGORY: &str = "lesson";
/// Hard cap on stored lessons per memory scope; the weakest are evicted first.
pub const MAX_LESSONS: usize = 40;
/// Lessons rendered into one turn's context.
pub const MAX_LESSONS_IN_CONTEXT: usize = 5;
const MAX_ERROR_CHARS: usize = 140;
const MAX_VALUE_CHARS: usize = 60;
const MAX_ARGS_CHARS: usize = 200;

/// Words that make a failure look like a usage mistake worth learning from.
const USAGE_HINTS: &[&str] = &[
    "invalid",
    "missing",
    "unknown",
    "unexpected",
    "required",
    "unrecognized",
    "unrecognised",
    "not a valid",
    "expected",
    "usage",
    "no such",
    "cannot parse",
    "failed to parse",
    "schema",
    "unsupported",
    "must be",
    "malformed",
];

/// Failures that say nothing about how the tool should be called.
const TRANSIENT_HINTS: &[&str] = &[
    "timed out",
    "timeout",
    "connection",
    "rate limit",
    "429",
    "denied",
    "approval",
    "cancel",
    "interrupted",
    "unauthorized",
    "forbidden",
    "401",
    "403",
    "budget",
    "quota",
    "unavailable",
];

/// Argument names that are never recorded, not even their keys' values.
const SECRET_KEY_HINTS: &[&str] = &[
    "token",
    "key",
    "secret",
    "password",
    "passwd",
    "auth",
    "cookie",
    "credential",
    "bearer",
];

/// One finished tool call as the loop saw it.
pub struct ToolObservation<'a> {
    pub tool: &'a str,
    pub args: &'a Value,
    pub success: bool,
    /// Model-facing output; for failures it is already credential-scrubbed.
    pub output: &'a str,
}

/// A correction worth remembering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lesson {
    pub tool: String,
    /// Scrubbed, truncated failure text.
    pub error: String,
    pub wrong_args: String,
    pub right_args: String,
}

struct PendingFailure {
    error: String,
    args: Value,
}

/// Per-turn watcher that pairs a failed call with the later call that fixed it.
#[derive(Default)]
pub struct LessonTracker {
    pending: HashMap<String, PendingFailure>,
}

impl LessonTracker {
    /// Feed one finished call. Returns a lesson when it completes a
    /// failure → corrected-success pair.
    pub fn observe(&mut self, obs: &ToolObservation<'_>) -> Option<Lesson> {
        if !obs.success {
            if is_usage_error(obs.output) {
                self.pending.insert(
                    obs.tool.to_string(),
                    PendingFailure {
                        error: clip(
                            &crate::security::scrub(first_line(obs.output)),
                            MAX_ERROR_CHARS,
                        ),
                        args: obs.args.clone(),
                    },
                );
            }
            return None;
        }
        let failure = self.pending.remove(obs.tool)?;
        if &failure.args == obs.args {
            return None;
        }
        Some(Lesson {
            tool: obs.tool.to_string(),
            error: failure.error,
            wrong_args: describe_args(&failure.args),
            right_args: describe_args(obs.args),
        })
    }
}

fn first_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// True for failures that read like "you called me wrong".
pub fn is_usage_error(output: &str) -> bool {
    let lower = output.to_lowercase();
    !TRANSIENT_HINTS.iter().any(|h| lower.contains(h))
        && USAGE_HINTS.iter().any(|h| lower.contains(h))
}

fn is_secret_key(name: &str) -> bool {
    let lower = name.to_lowercase();
    SECRET_KEY_HINTS.iter().any(|h| lower.contains(h))
}

/// Compact, scrubbed description of a call's arguments: sorted names, with a
/// short scalar value where it is safe to show one.
fn describe_args(args: &Value) -> String {
    let Some(map) = args.as_object() else {
        return "(none)".into();
    };
    let mut names: Vec<&String> = map.keys().collect();
    names.sort();
    let parts: Vec<String> = names
        .into_iter()
        .map(|name| {
            if is_secret_key(name) {
                return name.clone();
            }
            let shown = match &map[name] {
                Value::String(s) if s.chars().count() <= MAX_VALUE_CHARS && !s.contains('\n') => {
                    Some(format!("\"{}\"", crate::security::scrub(s)))
                }
                Value::Bool(b) => Some(b.to_string()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            };
            match shown {
                Some(value) => format!("{name}={value}"),
                None => name.clone(),
            }
        })
        .collect();
    clip(&parts.join(", "), MAX_ARGS_CHARS)
}

/// Stable key for one `(tool, error class)`: digits and case are normalised
/// away so "line 12" and "line 40" collapse into one lesson.
pub fn lesson_key(lesson: &Lesson) -> String {
    let class: String = lesson
        .error
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_ascii_digit())
        .take(60)
        .collect();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    class.hash(&mut hasher);
    format!("lesson:{}:{:08x}", lesson.tool, hasher.finish() as u32)
}

fn render_content(lesson: &Lesson, seen: u32) -> String {
    format!(
        "Tool `{}` rejected a call ({}). It failed with [{}] and worked with [{}]. (seen {}×)",
        lesson.tool, lesson.error, lesson.wrong_args, lesson.right_args, seen
    )
}

fn seen_count(content: &str) -> u32 {
    content
        .rsplit("(seen ")
        .next()
        .and_then(|tail| tail.split('×').next())
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or(1)
}

/// Persist a lesson: bump the counter of an existing one, otherwise add it and
/// evict the weakest lessons beyond [`MAX_LESSONS`]. Best effort — memory
/// trouble must never fail a turn.
pub async fn save_lesson(mem: &dyn Memory, lesson: &Lesson) {
    let key = lesson_key(lesson);
    let seen = match mem.get(&key).await {
        Ok(Some(existing)) => seen_count(&existing.content).saturating_add(1),
        _ => 1,
    };
    let category = MemoryCategory::Custom(LESSON_CATEGORY.into());
    if mem
        .store(&key, &render_content(lesson, seen), category.clone(), None)
        .await
        .is_err()
    {
        return;
    }
    if seen > 1 {
        return;
    }
    let Ok(mut all) = mem.list(Some(&category), None).await else {
        return;
    };
    if all.len() <= MAX_LESSONS {
        return;
    }
    all.sort_by(|a, b| {
        seen_count(&a.content)
            .cmp(&seen_count(&b.content))
            .then_with(|| a.timestamp.cmp(&b.timestamp))
    });
    let excess = all.len() - MAX_LESSONS;
    for weakest in all.into_iter().take(excess) {
        let _ = mem.forget(&weakest.key).await;
    }
}

/// Lessons to show in this turn's context: most-confirmed first, newest as
/// the tie-break, at most [`MAX_LESSONS_IN_CONTEXT`].
pub async fn recall_lines(mem: &dyn Memory) -> Vec<String> {
    let category = MemoryCategory::Custom(LESSON_CATEGORY.into());
    let Ok(mut all) = mem.list(Some(&category), None).await else {
        return Vec::new();
    };
    all.retain(|e: &MemoryEntry| e.key.starts_with("lesson:"));
    all.sort_by(|a, b| {
        seen_count(&b.content)
            .cmp(&seen_count(&a.content))
            .then_with(|| b.timestamp.cmp(&a.timestamp))
    });
    all.into_iter()
        .take(MAX_LESSONS_IN_CONTEXT)
        .map(|e| format!("- lesson: {}\n", e.content))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call<'a>(
        tool: &'a str,
        args: &'a Value,
        success: bool,
        output: &'a str,
    ) -> ToolObservation<'a> {
        ToolObservation {
            tool,
            args,
            success,
            output,
        }
    }

    #[test]
    fn a_corrected_call_becomes_a_lesson() {
        let mut tracker = LessonTracker::default();
        let bad = json!({"path": "a.txt", "mode": "w"});
        let good = json!({"path": "a.txt", "mode": "write"});
        assert!(
            tracker
                .observe(&call(
                    "file_write",
                    &bad,
                    false,
                    "Error: invalid mode 'w', expected write|append"
                ))
                .is_none()
        );
        let lesson = tracker
            .observe(&call("file_write", &good, true, "ok"))
            .unwrap();
        assert_eq!(lesson.tool, "file_write");
        assert!(lesson.error.contains("invalid mode"));
        assert!(lesson.wrong_args.contains("mode=\"w\""));
        assert!(lesson.right_args.contains("mode=\"write\""));
    }

    #[test]
    fn transient_failures_and_identical_retries_are_not_lessons() {
        let mut tracker = LessonTracker::default();
        let args = json!({"url": "https://x"});
        assert!(
            tracker
                .observe(&call("http", &args, false, "connection timed out"))
                .is_none()
        );
        assert!(tracker.observe(&call("http", &args, true, "ok")).is_none());

        let bad = json!({"q": "x"});
        tracker.observe(&call("search", &bad, false, "invalid query"));
        assert!(tracker.observe(&call("search", &bad, true, "ok")).is_none());
    }

    #[test]
    fn success_without_prior_failure_is_ignored_and_other_tools_do_not_pair() {
        let mut tracker = LessonTracker::default();
        let args = json!({"a": 1});
        assert!(tracker.observe(&call("t1", &args, true, "ok")).is_none());
        tracker.observe(&call("t1", &args, false, "missing field `b`"));
        assert!(
            tracker
                .observe(&call("t2", &json!({"a": 2}), true, "ok"))
                .is_none()
        );
    }

    #[test]
    fn secret_named_arguments_never_show_their_values() {
        let args = json!({"api_key": "sk-live-123", "name": "x"});
        let described = describe_args(&args);
        assert!(!described.contains("sk-live-123"));
        assert!(described.contains("api_key"));
        assert!(described.contains("name=\"x\""));
    }

    #[test]
    fn key_ignores_digits_and_case_so_repeats_dedupe() {
        let mk = |error: &str| Lesson {
            tool: "t".into(),
            error: error.into(),
            wrong_args: String::new(),
            right_args: String::new(),
        };
        assert_eq!(
            lesson_key(&mk("Invalid line 12")),
            lesson_key(&mk("invalid LINE 40"))
        );
        assert_ne!(
            lesson_key(&mk("invalid line")),
            lesson_key(&mk("missing field"))
        );
    }

    #[test]
    fn seen_counter_round_trips_through_content() {
        let lesson = Lesson {
            tool: "t".into(),
            error: "e".into(),
            wrong_args: "a".into(),
            right_args: "b".into(),
        };
        assert_eq!(seen_count(&render_content(&lesson, 7)), 7);
        assert_eq!(seen_count("no counter"), 1);
    }

    fn sqlite() -> (tempfile::TempDir, neuro_memory::SqliteMemory) {
        let dir = tempfile::tempdir().unwrap();
        let mem = neuro_memory::SqliteMemory::new("test", dir.path()).unwrap();
        (dir, mem)
    }

    fn lesson(tool: &str, error: &str) -> Lesson {
        Lesson {
            tool: tool.into(),
            error: error.into(),
            wrong_args: "a".into(),
            right_args: "b".into(),
        }
    }

    #[tokio::test]
    async fn repeats_bump_a_counter_instead_of_adding_rows() {
        let (_dir, mem) = sqlite();
        let l = lesson("shell", "unknown flag --x");
        save_lesson(&mem, &l).await;
        save_lesson(&mem, &l).await;
        save_lesson(&mem, &l).await;
        let all = mem
            .list(Some(&MemoryCategory::Custom(LESSON_CATEGORY.into())), None)
            .await
            .unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(seen_count(&all[0].content), 3);
    }

    #[tokio::test]
    async fn the_lesson_set_is_capped_and_keeps_the_confirmed_ones() {
        let (_dir, mem) = sqlite();
        let confirmed = lesson("keeper", "invalid thing");
        save_lesson(&mem, &confirmed).await;
        save_lesson(&mem, &confirmed).await;
        for i in 0..(MAX_LESSONS + 5) {
            save_lesson(&mem, &lesson(&format!("tool{i}"), "invalid x")).await;
        }
        let all = mem
            .list(Some(&MemoryCategory::Custom(LESSON_CATEGORY.into())), None)
            .await
            .unwrap();
        assert_eq!(all.len(), MAX_LESSONS);
        assert!(all.iter().any(|e| e.key == lesson_key(&confirmed)));
    }

    #[tokio::test]
    async fn recall_lines_are_bounded_and_strongest_first() {
        let (_dir, mem) = sqlite();
        let strong = lesson("strong", "invalid a");
        for _ in 0..3 {
            save_lesson(&mem, &strong).await;
        }
        for i in 0..8 {
            save_lesson(&mem, &lesson(&format!("t{i}"), "invalid b")).await;
        }
        let lines = recall_lines(&mem).await;
        assert_eq!(lines.len(), MAX_LESSONS_IN_CONTEXT);
        assert!(lines[0].contains("`strong`"));
    }
}
