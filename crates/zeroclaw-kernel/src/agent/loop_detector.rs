//! Loop detection guardrail for the agent tool-call loop.

use std::collections::VecDeque;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

// ── Configuration ────────────────────────────────────────────────

/// Configuration for the loop detector, typically derived from
/// `PacingConfig` fields at the call site.
#[derive(Debug, Clone)]
pub struct LoopDetectorConfig {
    /// Master switch. When `false`, `record` always returns `Ok`.
    pub enabled: bool,
    /// Recent-call lookback for exact-repeat and no-progress analysis.
    /// Ping-pong analysis may retain more calls to reach its Break threshold.
    pub window_size: usize,
    /// How many consecutive exact-repeat calls before escalation starts.
    pub max_repeats: usize,
    /// How many same-tool/same-result calls before no-progress escalation starts.
    pub no_progress_min_calls: usize,
    /// Full A↔B cycles before the first ping-pong Warning. Block at
    /// `min_cycles + 1`, Break at `min_cycles + 2`. Defaults to 8 so a
    /// normal multi-file read/write workflow is not aborted at six cycles.
    pub ping_pong_min_cycles: usize,
}

impl Default for LoopDetectorConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            window_size: 20,
            max_repeats: 3,
            no_progress_min_calls: 5,
            ping_pong_min_cycles: 8,
        }
    }
}

// ── Result enum ──────────────────────────────────────────────────

/// Outcome of a loop-detection check after recording a tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopDetectionResult {
    /// No pattern detected — continue normally.
    Ok,
    /// A suspicious pattern was detected; the caller should inject a
    /// system-level nudge message into the conversation.
    Warning(String),
    /// The tool call should be refused (output replaced with an error).
    Block(String),
    /// The agent turn should be terminated immediately.
    Break(String),
}

// ── Internal types ───────────────────────────────────────────────

/// A single recorded tool invocation inside the sliding window.
#[derive(Debug, Clone)]
struct ToolCallRecord {
    /// Tool name.
    name: String,
    /// Hash of the serialised arguments.
    args_hash: u64,
    /// Hash of the tool's output/result.
    result_hash: u64,
}

/// Produce a deterministic hash for a JSON value that is invariant under
/// object-key reordering.  Implemented as a streaming walker that feeds
/// structural tags + sorted keys + leaves directly to a [`Hasher`], so the
/// only allocations along the path are the per-vector key slices plus a
/// short owned `String` per numeric leaf for the canonical-text form.
///
/// The hot path is `record()` in `collect_tool_results`, called once per
/// successful tool call inside the agent loop.  The previous implementation
/// (`canonicalise` + `serde_json::to_string`) deep-cloned the entire args
/// tree and then serialised it, so on long tool-heavy turns each call added
/// one tree-sized `Value` clone plus one proportional owned `String`.
/// This streaming form avoids both: code review of the walker establishes
/// the changed allocation shape; the regression suite in this module
/// (see `streaming_hash_matches_legacy_canonicalise_equivalence`) pins the
/// resulting equality classes and confirms the walker does not panic on
/// large inputs. RSS / monotonic-arena behavior is not measured here.
fn hash_value(value: &serde_json::Value) -> u64 {
    let mut hasher = DefaultHasher::new();
    hash_value_into(value, &mut hasher);
    hasher.finish()
}

/// Walker backing [`hash_value`].  Emits a deterministic byte stream keyed by
/// structure: structural tags disambiguate `"123"` (string) from `123`
/// (number), `true` from `"true"`, `null` from `"null"`.  Object keys are
/// sorted on the fly; the key→value boundary is marked so two objects with
/// the same keys and leaves hash identically regardless of insertion order.
fn hash_value_into<H: Hasher>(value: &serde_json::Value, hasher: &mut H) {
    match value {
        serde_json::Value::Null => {
            "null".hash(hasher);
        }
        serde_json::Value::Bool(b) => {
            "bool".hash(hasher);
            b.hash(hasher);
        }
        serde_json::Value::Number(n) => {
            "num".hash(hasher);
            // Hash the canonical serialized text instead of `Number::hash`.
            // `serde_json::Number`'s `Hash` impl routes integer `0` and float
            // `0.0` through `0.0f64.to_bits()` and they collide, and it
            // normalizes `+0.0` / `-0.0`. The legacy `canonicalise` +
            // `serde_json::to_string` path produced `"0"`, `"0.0"`, and
            // `"-0.0"` as distinct tokens; this preserves that equality
            // classification per the reference oracle.
            let text = n.to_string();
            text.len().hash(hasher);
            text.hash(hasher);
        }
        serde_json::Value::String(s) => {
            "str".hash(hasher);
            // Length-prefix the string content so that, e.g. ["ab", "c"] and
            // ["a", "bc"] (different leaf structure) cannot collide.
            s.len().hash(hasher);
            s.hash(hasher);
        }
        serde_json::Value::Array(arr) => {
            "arr".hash(hasher);
            arr.len().hash(hasher);
            for item in arr {
                hash_value_into(item, hasher);
            }
        }
        serde_json::Value::Object(map) => {
            "obj".hash(hasher);
            map.len().hash(hasher);
            // Sort keys on the fly. `Vec<(&String, &Value)>` is the only
            // allocation; the values themselves are borrowed, so a 1 MB
            // payload costs (key references + Vec overhead) rather than a
            // second tree-sized clone.
            let mut sorted: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            sorted.sort_by_key(|(k, _)| *k);
            for (k, v) in sorted {
                // Mark the key→value boundary so, e.g. `{"ab":"c"}` and
                // `{"a":"bc"}` cannot collide on a shared suffix.
                0u8.hash(hasher);
                k.len().hash(hasher);
                k.hash(hasher);
                1u8.hash(hasher);
                hash_value_into(v, hasher);
            }
        }
    }
}

fn hash_str(s: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    s.hash(&mut hasher);
    hasher.finish()
}

// ── Detector ─────────────────────────────────────────────────────

/// Stateful loop detector that lives for the duration of a single
/// `run_tool_call_loop` invocation.
#[derive(Clone)]
pub struct LoopDetector {
    config: LoopDetectorConfig,
    window: VecDeque<ToolCallRecord>,
    retained_window_size: usize,
}

/// Calls that must remain in the sliding window for ping-pong Break.
/// Break fires at `min_cycles + 2` full A↔B cycles ⇒ `2 * (min_cycles + 2)`.
fn ping_pong_break_window_calls(min_cycles: usize) -> usize {
    2usize.saturating_mul(min_cycles.max(1).saturating_add(2))
}

impl LoopDetector {
    pub fn new(config: LoopDetectorConfig) -> Self {
        // Retain enough ping-pong history without widening the configured
        // lookback used by the other detectors.
        let min_window = ping_pong_break_window_calls(config.ping_pong_min_cycles);
        let retained_window_size = config.window_size.max(min_window).max(1);
        Self {
            // Grow with recorded calls; a large configured threshold must not
            // allocate its full history before the turn has recorded anything.
            window: VecDeque::new(),
            retained_window_size,
            config,
        }
    }

    /// The configured recent-call window, newest first, shared by the
    /// exact-repeat preflight, exact-repeat detection, and no-progress detection.
    fn configured_lookback(&self) -> impl Iterator<Item = &ToolCallRecord> {
        self.window
            .iter()
            .rev()
            .take(self.config.window_size.max(1))
    }

    /// Check exact-repeat arguments before dispatch, including a batch preview.
    pub fn check_before_call(&self, name: &str, args: &serde_json::Value) -> LoopDetectionResult {
        if !self.config.enabled {
            return LoopDetectionResult::Ok;
        }
        let hash = hash_value(args);
        let repeats = self
            .configured_lookback()
            .take_while(|call| call.name == name && call.args_hash == hash)
            .count();
        if repeats >= self.config.max_repeats {
            LoopDetectionResult::Block(crate::i18n::get_required_cli_string_with_args(
                "turn-loop-repeat-refused",
                &[("tool", name), ("repeats", &repeats.to_string())],
            ))
        } else {
            LoopDetectionResult::Ok
        }
    }

    pub fn record(
        &mut self,
        name: &str,
        args: &serde_json::Value,
        result: &str,
    ) -> LoopDetectionResult {
        if !self.config.enabled {
            return LoopDetectionResult::Ok;
        }

        let record = ToolCallRecord {
            name: name.to_string(),
            args_hash: hash_value(args),
            result_hash: hash_str(result),
        };

        // Maintain sliding window.
        if self.window.len() >= self.retained_window_size {
            self.window.pop_front();
        }
        self.window.push_back(record);

        // Run detectors in escalation order (most severe first).
        if let Some(result) = self.detect_exact_repeat() {
            return result;
        }
        if let Some(result) = self.detect_ping_pong() {
            return result;
        }
        if let Some(result) = self.detect_no_progress() {
            return result;
        }

        LoopDetectionResult::Ok
    }

    fn detect_exact_repeat(&self) -> Option<LoopDetectionResult> {
        let max = self.config.max_repeats;
        if self.window.len() < max {
            return None;
        }

        let last = self.window.back()?;
        let consecutive = self
            .configured_lookback()
            .take_while(|r| r.name == last.name && r.args_hash == last.args_hash)
            .count();

        if consecutive >= max + 2 {
            Some(LoopDetectionResult::Break(format!(
                "Circuit breaker: tool '{}' called {} times consecutively with identical arguments",
                last.name, consecutive
            )))
        } else if consecutive > max {
            Some(LoopDetectionResult::Block(format!(
                "Blocked: tool '{}' called {} times consecutively with identical arguments",
                last.name, consecutive
            )))
        } else if consecutive >= max {
            Some(LoopDetectionResult::Warning(format!(
                "Warning: tool '{}' has been called {} times consecutively with identical arguments. \
                 Try a different approach.",
                last.name, consecutive
            )))
        } else {
            None
        }
    }

    /// Pattern 2: Two tools alternating (A->B->A->B) for
    /// [`LoopDetectorConfig::ping_pong_min_cycles`]+ full cycles.
    fn detect_ping_pong(&self) -> Option<LoopDetectionResult> {
        let min_cycles = self.config.ping_pong_min_cycles.max(1);
        // An unrepresentable number of calls cannot occur in this history.
        let needed = min_cycles.checked_mul(2)?;

        if self.window.len() < needed {
            return None;
        }

        let tail: Vec<&ToolCallRecord> = self.window.iter().rev().take(needed).collect();
        // tail[0] is most recent; pattern: A, B, A, B, ...
        let a_name = &tail[0].name;
        let b_name = &tail[1].name;

        if a_name == b_name {
            return None;
        }

        let is_ping_pong = tail.iter().enumerate().all(|(i, r)| {
            if i % 2 == 0 {
                &r.name == a_name
            } else {
                &r.name == b_name
            }
        });

        if !is_ping_pong {
            return None;
        }

        // Count total alternating length for escalation.
        let mut cycles = min_cycles;
        let extended: Vec<&ToolCallRecord> = self.window.iter().rev().collect();
        for extra_pair in extended.chunks(2).skip(min_cycles) {
            if extra_pair.len() == 2
                && &extra_pair[0].name == a_name
                && &extra_pair[1].name == b_name
            {
                cycles += 1;
            } else {
                break;
            }
        }

        if cycles >= min_cycles + 2 {
            Some(LoopDetectionResult::Break(format!(
                "Circuit breaker: tools '{}' and '{}' have been alternating for {} cycles",
                a_name, b_name, cycles
            )))
        } else if cycles > min_cycles {
            Some(LoopDetectionResult::Block(format!(
                "Blocked: tools '{}' and '{}' have been alternating for {} cycles",
                a_name, b_name, cycles
            )))
        } else {
            Some(LoopDetectionResult::Warning(format!(
                "Warning: tools '{}' and '{}' appear to be alternating ({} cycles). \
                 Consider a different strategy.",
                a_name, b_name, cycles
            )))
        }
    }

    /// Pattern 3: Same tool called `no_progress_min_calls`+ times (with
    /// different args each time) but producing the exact same result hash every
    /// time, counted across the configured lookback so interleaved unrelated
    /// calls do not reset the streak.
    ///
    /// Unlike exact-repeat and ping-pong this pattern caps at `Block`: identical
    /// bytes from *different* arguments is ambiguous (empty search results,
    /// idempotent reads, batch membership checks all look like this), so the
    /// turn keeps running under repeated block messages rather than being torn
    /// down. A genuinely stuck agent still terminates at `max_tool_iterations`,
    /// where the graceful summary runs.
    fn detect_no_progress(&self) -> Option<LoopDetectionResult> {
        let min_calls = self.config.no_progress_min_calls;

        if self.window.len() < min_calls {
            return None;
        }

        let last = self.window.back()?;
        // the stuck agent ran 43 near-duplicate shell calls returning
        // byte-identical output, interleaved with other tools; filter (not a
        // consecutive take_while) is what lets that non-adjacent run be counted.
        let same_tool_same_result: Vec<&ToolCallRecord> = self
            .configured_lookback()
            .filter(|r| r.name == last.name && r.result_hash == last.result_hash)
            .collect();

        let count = same_tool_same_result.len();
        if count < min_calls {
            return None;
        }

        // Verify they have *different* args (otherwise exact_repeat handles it).
        let unique_args: std::collections::HashSet<u64> =
            same_tool_same_result.iter().map(|r| r.args_hash).collect();
        if unique_args.len() < 2 {
            // All same args — this is exact-repeat territory, not no-progress.
            return None;
        }

        if count > min_calls {
            Some(LoopDetectionResult::Block(format!(
                "Blocked: tool '{}' called {} times with different arguments but identical results",
                last.name, count
            )))
        } else {
            Some(LoopDetectionResult::Warning(format!(
                "Warning: tool '{}' called {} times with different arguments but identical results. \
                 The current approach may not be making progress.",
                last.name, count
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn default_config() -> LoopDetectorConfig {
        LoopDetectorConfig::default()
    }

    fn config_with_repeats(max_repeats: usize) -> LoopDetectorConfig {
        LoopDetectorConfig {
            max_repeats,
            ..Default::default()
        }
    }

    // ── Exact repeat tests ───────────────────────────────────────

    #[test]
    fn exact_repeat_warning_at_threshold() {
        let mut det = LoopDetector::new(config_with_repeats(3));
        let args = json!({"path": "/tmp/foo"});

        assert_eq!(
            det.record("file_read", &args, "contents"),
            LoopDetectionResult::Ok
        );
        assert_eq!(
            det.record("file_read", &args, "contents"),
            LoopDetectionResult::Ok
        );
        // 3rd consecutive = warning
        match det.record("file_read", &args, "contents") {
            LoopDetectionResult::Warning(msg) => {
                assert!(msg.contains("file_read"));
                assert!(msg.contains("3 times"));
            }
            other => panic!("expected Warning, got {other:?}"),
        }
    }

    #[test]
    fn exact_repeat_block_at_threshold_plus_one() {
        let mut det = LoopDetector::new(config_with_repeats(3));
        let args = json!({"cmd": "ls"});

        for _ in 0..3 {
            det.record("shell", &args, "output");
        }
        match det.record("shell", &args, "output") {
            LoopDetectionResult::Block(msg) => {
                assert!(msg.contains("shell"));
                assert!(msg.contains("4 times"));
            }
            other => panic!("expected Block, got {other:?}"),
        }
    }

    #[test]
    fn exact_repeat_break_at_threshold_plus_two() {
        let mut det = LoopDetector::new(config_with_repeats(3));
        let args = json!({"q": "test"});

        for _ in 0..4 {
            det.record("search", &args, "no results");
        }
        match det.record("search", &args, "no results") {
            LoopDetectionResult::Break(msg) => {
                assert!(msg.contains("Circuit breaker"));
                assert!(msg.contains("search"));
            }
            other => panic!("expected Break, got {other:?}"),
        }
    }

    #[test]
    fn exact_repeat_resets_on_different_call() {
        let mut det = LoopDetector::new(config_with_repeats(3));
        let args = json!({"x": 1});

        det.record("tool_a", &args, "r1");
        det.record("tool_a", &args, "r1");
        // Interject a different tool — resets the consecutive exact-repeat streak.
        det.record("tool_b", &json!({}), "r2");
        det.record("tool_a", &args, "r1");
        // Only 2 consecutive exact repeats now; a different-result call must
        // not trip exact-repeat (and distinct results keep no-progress quiet).
        assert_eq!(
            det.record("tool_a", &json!({"x": 999}), "r_distinct"),
            LoopDetectionResult::Ok
        );
    }

    // ── Ping-pong tests ──────────────────────────────────────────

    fn config_with_ping_pong_min_cycles(ping_pong_min_cycles: usize) -> LoopDetectorConfig {
        LoopDetectorConfig {
            ping_pong_min_cycles,
            ..Default::default()
        }
    }

    #[test]
    fn ping_pong_warning_at_configured_min_cycles() {
        let mut det = LoopDetector::new(config_with_ping_pong_min_cycles(4));
        let args = json!({});

        // 4 full cycles = 8 calls: A B A B A B A B
        for i in 0..8 {
            let name = if i % 2 == 0 { "read" } else { "write" };
            let result = det.record(name, &args, &format!("r{i}"));
            if i < 7 {
                assert_eq!(result, LoopDetectionResult::Ok, "iteration {i}");
            } else {
                match result {
                    LoopDetectionResult::Warning(msg) => {
                        assert!(msg.contains("read"));
                        assert!(msg.contains("write"));
                        assert!(msg.contains("4 cycles"));
                    }
                    other => panic!("expected Warning at cycle 4, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn ping_pong_default_allows_six_cycles_without_break() {
        // Ordinary multi-file workflows must tolerate six A↔B cycles.
        let mut det = LoopDetector::new(default_config());
        let args = json!({});
        for i in 0..(6 * 2) {
            let name = if i % 2 == 0 { "file_write" } else { "shell" };
            let result = det.record(name, &args, &format!("r{i}"));
            assert_eq!(
                result,
                LoopDetectionResult::Ok,
                "default min cycles must tolerate 6 ping-pong cycles (call {i})"
            );
        }
    }

    #[test]
    fn ping_pong_extreme_thresholds_do_not_allocate_or_overflow() {
        let args = json!({});
        for min_cycles in [usize::MAX / 2, usize::MAX / 2 + 1, usize::MAX] {
            for enabled in [true, false] {
                let mut det = LoopDetector::new(LoopDetectorConfig {
                    enabled,
                    ping_pong_min_cycles: min_cycles,
                    ..Default::default()
                });
                assert_eq!(det.window.capacity(), 0);
                for i in 0..4 {
                    let name = if i % 2 == 0 { "read" } else { "write" };
                    assert_eq!(
                        det.record(name, &args, &format!("r{i}")),
                        LoopDetectionResult::Ok,
                    );
                }
            }
        }
    }

    #[test]
    fn ping_pong_raises_undersized_window_so_break_stays_reachable() {
        // A 12-entry window cannot hold Break for min_cycles=8 (needs 20).
        let mut det = LoopDetector::new(LoopDetectorConfig {
            window_size: 12,
            ping_pong_min_cycles: 8,
            ..Default::default()
        });
        let args = json!({});
        // Warning at 8 cycles (16 calls), Block at 9 (18), Break at 10 (20).
        let mut last = LoopDetectionResult::Ok;
        for i in 0..20 {
            let name = if i % 2 == 0 { "read" } else { "write" };
            last = det.record(name, &args, &format!("r{i}"));
        }
        match last {
            LoopDetectionResult::Break(msg) => {
                assert!(msg.contains("read") && msg.contains("write"));
                assert!(msg.contains("10 cycles"));
            }
            other => panic!("expected Break after raised window retained 20 calls, got {other:?}"),
        }
    }

    #[test]
    fn ping_pong_escalates_with_more_cycles() {
        let mut det = LoopDetector::new(config_with_ping_pong_min_cycles(4));
        let args = json!({});

        // 5 cycles = 10 calls.  The 10th call (completing cycle 5) triggers Block.
        for i in 0..10 {
            let name = if i % 2 == 0 { "fetch" } else { "parse" };
            det.record(name, &args, &format!("r{i}"));
        }
        // 11th call extends to 5.5 cycles; detector still counts 5 full -> Block.
        let r = det.record("fetch", &args, "r10");
        match r {
            LoopDetectionResult::Block(msg) => {
                assert!(msg.contains("fetch"));
                assert!(msg.contains("parse"));
                assert!(msg.contains("5 cycles"));
            }
            other => panic!("expected Block at 5 cycles, got {other:?}"),
        }
    }

    #[test]
    fn ping_pong_not_triggered_for_same_tool() {
        let mut det = LoopDetector::new(default_config());
        let args = json!({});

        // Same tool repeated is not ping-pong.
        for _ in 0..10 {
            det.record("read", &args, "data");
        }
        // The exact_repeat detector fires, not ping_pong.
        // Verify by checking message content doesn't mention "alternating".
        let r = det.record("read", &args, "data");
        if let LoopDetectionResult::Break(msg) | LoopDetectionResult::Block(msg) = r {
            assert!(
                !msg.contains("alternating"),
                "should be exact-repeat, not ping-pong"
            );
        }
    }

    // ── No-progress tests ────────────────────────────────────────

    #[test]
    fn no_progress_warning_at_five_different_args_same_result() {
        let mut det = LoopDetector::new(default_config());

        for i in 0..5 {
            let args = json!({"query": format!("attempt_{i}")});
            let result = det.record("search", &args, "no results found");
            if i < 4 {
                assert_eq!(result, LoopDetectionResult::Ok, "iteration {i}");
            } else {
                match result {
                    LoopDetectionResult::Warning(msg) => {
                        assert!(msg.contains("search"));
                        assert!(msg.contains("identical results"));
                    }
                    other => panic!("expected Warning, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn no_progress_escalates_to_block_and_caps_there() {
        let mut det = LoopDetector::new(default_config());

        // 6 calls with different args, same result.
        for i in 0..6 {
            let args = json!({"q": format!("v{i}")});
            det.record("web_fetch", &args, "timeout");
        }
        // 7th call: count=7. Exact-repeat would break here; no-progress must not.
        let r7 = det.record("web_fetch", &json!({"q": "v6"}), "timeout");
        match r7 {
            LoopDetectionResult::Block(msg) => {
                assert!(msg.contains("web_fetch"));
                assert!(msg.contains("7 times"));
                assert!(msg.contains("identical results"));
            }
            other => panic!("expected Block at 7 calls, got {other:?}"),
        }
    }

    #[test]
    fn no_progress_never_breaks_at_high_call_counts() {
        // Identical bytes across *different* arguments is ambiguous (empty
        // search results, idempotent reads), so the detector must keep
        // returning Block instead of tearing the turn down.
        let mut det = LoopDetector::new(LoopDetectorConfig {
            window_size: 40,
            ..Default::default()
        });

        for i in 0..12 {
            let args = json!({"id": format!("member_{i}")});
            let r = det.record("search", &args, "[]");
            assert!(
                !matches!(r, LoopDetectionResult::Break(_)),
                "no-progress must never Break (call {i}, got {r:?})"
            );
        }

        match det.record("search", &json!({"id": "member_12"}), "[]") {
            LoopDetectionResult::Block(msg) => {
                assert!(msg.contains("13 times"), "got: {msg}");
                assert!(msg.contains("identical results"), "got: {msg}");
            }
            other => panic!("expected Block at 13 calls, got {other:?}"),
        }
    }

    #[test]
    fn no_progress_min_calls_is_configurable() {
        let mut det = LoopDetector::new(LoopDetectorConfig {
            no_progress_min_calls: 3,
            ..Default::default()
        });

        for i in 0..2 {
            let args = json!({"q": format!("v{i}")});
            assert_eq!(
                det.record("search", &args, "none"),
                LoopDetectionResult::Ok,
                "iteration {i}"
            );
        }
        match det.record("search", &json!({"q": "v2"}), "none") {
            LoopDetectionResult::Warning(msg) => {
                assert!(msg.contains("3 times"), "got: {msg}");
            }
            other => panic!("expected Warning at the configured threshold, got {other:?}"),
        }
    }

    #[test]
    fn no_progress_not_triggered_when_results_differ() {
        let mut det = LoopDetector::new(default_config());

        for i in 0..8 {
            let args = json!({"q": format!("v{i}")});
            let result = det.record("search", &args, &format!("result_{i}"));
            assert_eq!(result, LoopDetectionResult::Ok, "iteration {i}");
        }
    }

    #[test]
    fn no_progress_triggered_when_interleaved_with_other_calls() {
        // same tool + same result repeated non-consecutively, with
        // varied unrelated calls interleaved, must still be detected. The old
        // take_while logic reset the streak on any interleaved call.
        let mut det = LoopDetector::new(default_config());

        let mut last = LoopDetectionResult::Ok;
        for i in 0..5 {
            let args = json!({"q": format!("v{i}")});
            last = det.record("search", &args, "no results found");
            // Interleave a distinct unrelated tool each time so neither
            // ping-pong nor exact-repeat fires before no-progress.
            det.record(
                &format!("reader_{i}"),
                &json!({"path": format!("/f{i}")}),
                &format!("body_{i}"),
            );
        }

        match last {
            LoopDetectionResult::Warning(msg) => {
                assert!(msg.contains("search"), "got: {msg}");
                assert!(msg.contains("identical results"), "got: {msg}");
            }
            other => panic!("expected Warning on 5th interleaved probe, got {other:?}"),
        }
    }

    #[test]
    fn no_progress_not_triggered_when_all_args_identical() {
        // If args are all the same, exact_repeat should fire, not no_progress.
        let mut det = LoopDetector::new(config_with_repeats(6));
        let args = json!({"q": "same"});

        for _ in 0..5 {
            det.record("search", &args, "no results");
        }
        // 6th call = exact repeat at threshold (max_repeats=6) -> Warning.
        // no_progress requires >=2 unique args, so it must NOT fire.
        let r = det.record("search", &args, "no results");
        match r {
            LoopDetectionResult::Warning(msg) => {
                assert!(
                    msg.contains("identical arguments"),
                    "should be exact-repeat Warning, got: {msg}"
                );
            }
            other => panic!("expected exact-repeat Warning, got {other:?}"),
        }
    }

    // ── Disabled / config tests ──────────────────────────────────

    #[test]
    fn disabled_detector_always_returns_ok() {
        let config = LoopDetectorConfig {
            enabled: false,
            ..Default::default()
        };
        let mut det = LoopDetector::new(config);
        let args = json!({"x": 1});

        for _ in 0..20 {
            assert_eq!(det.record("tool", &args, "same"), LoopDetectionResult::Ok);
        }
    }

    #[test]
    fn window_size_limits_memory_at_effective_ping_pong_capacity() {
        for (requested, effective) in [(5, 20), (30, 30)] {
            let mut det = LoopDetector::new(LoopDetectorConfig {
                window_size: requested,
                ..Default::default()
            });
            let args = json!({"x": 1});
            for i in 0..effective {
                det.record(&format!("tool_{i}"), &args, "result");
            }
            assert_eq!(det.config.window_size, requested);
            assert_eq!(det.window.len(), effective);

            det.record("one_more", &args, "result");
            assert_eq!(det.window.len(), effective);
            assert_eq!(det.window.front().unwrap().name, "tool_1");
        }
    }

    #[test]
    fn ping_pong_retention_does_not_widen_exact_repeat_lookback() {
        let mut det = LoopDetector::new(LoopDetectorConfig {
            window_size: 3,
            max_repeats: 3,
            ..Default::default()
        });
        for i in 0..8 {
            let result = det.record("read", &json!({"path": "notes.txt"}), "same");
            if i < 2 {
                assert_eq!(result, LoopDetectionResult::Ok);
            } else {
                assert!(
                    matches!(result, LoopDetectionResult::Warning(_)),
                    "{result:?}"
                );
            }
        }
        assert_eq!(det.window.len(), 8);
    }

    #[test]
    fn ping_pong_retention_does_not_widen_no_progress_lookback() {
        let mut det = LoopDetector::new(LoopDetectorConfig {
            window_size: 5,
            no_progress_min_calls: 5,
            ..Default::default()
        });
        for i in 0..5 {
            if i != 0 {
                assert_eq!(
                    det.record(&format!("other_{i}"), &json!({}), "different"),
                    LoopDetectionResult::Ok
                );
            }
            assert_eq!(
                det.record("search", &json!({"query": i}), "no matches"),
                LoopDetectionResult::Ok
            );
        }
        assert_eq!(det.window.len(), 9);

        // Matching results inside the configured tail still escalate normally.
        det.record("search", &json!({"query": 5}), "no matches");
        det.record("search", &json!({"query": 6}), "no matches");
        det.record("search", &json!({"query": 7}), "no matches");
        assert!(matches!(
            det.record("search", &json!({"query": 8}), "no matches"),
            LoopDetectionResult::Warning(_)
        ));
    }

    // ── Ping-pong with varying args ─────────────────────────────

    #[test]
    fn ping_pong_detects_alternation_with_varying_args() {
        let mut det = LoopDetector::new(config_with_ping_pong_min_cycles(4));

        // A->B->A->B with different args each time — ping-pong cares only
        // about tool names, not argument equality.
        for i in 0..8 {
            let name = if i % 2 == 0 { "read" } else { "write" };
            let args = json!({"attempt": i});
            let result = det.record(name, &args, &format!("r{i}"));
            if i < 7 {
                assert_eq!(result, LoopDetectionResult::Ok, "iteration {i}");
            } else {
                match result {
                    LoopDetectionResult::Warning(msg) => {
                        assert!(msg.contains("read"));
                        assert!(msg.contains("write"));
                        assert!(msg.contains("4 cycles"));
                    }
                    other => panic!("expected Warning at cycle 4, got {other:?}"),
                }
            }
        }
    }

    // ── Window eviction test ────────────────────────────────────

    #[test]
    fn window_eviction_prevents_stale_pattern_detection() {
        let config = LoopDetectorConfig {
            window_size: 6,
            ..Default::default()
        };
        let mut det = LoopDetector::new(config);
        let args = json!({"x": 1});

        // 2 consecutive calls of "tool_a".
        det.record("tool_a", &args, "r");
        det.record("tool_a", &args, "r");

        // Fill the effective retained history to evict both old records.
        for i in 0..20 {
            det.record(&format!("other_{i}"), &json!({}), "ok");
        }
        assert_eq!(det.window.len(), 20);
        assert!(det.window.iter().all(|record| record.name != "tool_a"));
        assert_eq!(det.window.front().unwrap().name, "other_0");

        // Now "tool_a" again — only 1 consecutive, not 3.
        let r = det.record("tool_a", &args, "r");
        assert_eq!(
            r,
            LoopDetectionResult::Ok,
            "stale entries should be evicted"
        );
        assert_eq!(det.window.front().unwrap().name, "other_1");
    }

    // ── hash_value key-order independence ────────────────────────

    #[test]
    fn hash_value_is_key_order_independent() {
        let a = json!({"alpha": 1, "beta": 2});
        let b = json!({"beta": 2, "alpha": 1});
        assert_eq!(
            hash_value(&a),
            hash_value(&b),
            "hash_value must produce identical hashes regardless of JSON key order"
        );
    }

    #[test]
    fn hash_value_nested_key_order_independent() {
        let a = json!({"outer": {"x": 1, "y": 2}, "z": [1, 2]});
        let b = json!({"z": [1, 2], "outer": {"y": 2, "x": 1}});
        assert_eq!(
            hash_value(&a),
            hash_value(&b),
            "nested objects must also be key-order independent"
        );
    }

    #[test]
    fn hash_value_distinguishes_string_from_number_and_bool() {
        // The streaming walker tags leaves by JSON type, so a number `1`,
        // the string `"1"`, and the bool `true` must all produce distinct
        // hashes (this used to fall out of serde_json::to_string).
        let num = json!(1);
        let str_num = json!("1");
        let truthy = json!(true);
        assert_ne!(hash_value(&num), hash_value(&str_num));
        assert_ne!(hash_value(&num), hash_value(&truthy));
        assert_ne!(hash_value(&str_num), hash_value(&truthy));
        assert_ne!(hash_value(&json!(null)), hash_value(&json!("null")));
    }

    #[test]
    fn hash_value_distinguishes_array_ordering() {
        // Arrays are order-sensitive; [1, 2] and [2, 1] must hash differently.
        assert_ne!(
            hash_value(&json!([1, 2])),
            hash_value(&json!([2, 1])),
            "array ordering is part of the value and must affect the hash"
        );
    }

    #[test]
    fn hash_value_handles_large_args_without_panicking() {
        // Pin the streaming walker on a payload that would have triggered
        // a multi-MB transient allocation in the legacy canonicalise +
        // serde_json::to_string path. We do not assert on allocation count
        // (test-only instrumentation is brittle on glibc arenas) — we just
        // assert the hash is stable and the call returns.
        let big_payload = "x".repeat(1024 * 1024);
        let args = json!({ "body": big_payload, "kind": "echo" });
        let h1 = hash_value(&args);
        let h2 = hash_value(&args);
        assert_eq!(h1, h2, "hash must be deterministic for the same input");

        // And a permuted key order over the same payload must match.
        let args_permuted = json!({ "kind": "echo", "body": big_payload });
        assert_eq!(
            h1,
            hash_value(&args_permuted),
            "key-order independence must hold for large payloads too"
        );
    }

    // ── Legacy equivalence oracle ─────────────────────────────────

    /// Legacy canonicalisation: deep-clone with object keys sorted recursively.
    /// Retained as a **test-only oracle** so the streaming `hash_value` can be
    /// compared against the old `canonicalise` + `serde_json::to_string` + hash
    /// path on representative inputs.
    #[cfg(test)]
    fn legacy_canonicalise(value: &serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(map) => {
                let mut sorted: Vec<(&String, &serde_json::Value)> = map.iter().collect();
                sorted.sort_by_key(|(k, _)| *k);
                let new_map: serde_json::Map<String, serde_json::Value> = sorted
                    .into_iter()
                    .map(|(k, v)| (k.clone(), legacy_canonicalise(v)))
                    .collect();
                serde_json::Value::Object(new_map)
            }
            serde_json::Value::Array(arr) => {
                serde_json::Value::Array(arr.iter().map(legacy_canonicalise).collect())
            }
            other => other.clone(),
        }
    }

    /// Legacy hash path: canonicalise → `serde_json::to_string` → `DefaultHasher`.
    fn legacy_hash(value: &serde_json::Value) -> u64 {
        use std::hash::Hasher;
        let canonical = serde_json::to_string(&legacy_canonicalise(value)).unwrap_or_default();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        canonical.hash(&mut hasher);
        hasher.finish()
    }

    /// Equivalence battery: the streaming `hash_value` must classify the same
    /// value pairs as equal or different as the legacy `canonicalise` +
    /// `serde_json::to_string` + hash path across nested objects, arrays of
    /// objects, large and escaped strings, numbers, booleans, nulls, and mixed
    /// values.
    #[test]
    fn streaming_hash_matches_legacy_canonicalise_equivalence() {
        let cases: &[(&str, serde_json::Value, serde_json::Value, bool)] = &[
            // Same logical content, different key order → equal
            (
                "key-order",
                json!({"alpha": 1, "beta": 2}),
                json!({"beta": 2, "alpha": 1}),
                true,
            ),
            // Nested objects, key-order invariant
            (
                "nested-objects",
                json!({"outer": {"inner": {"a": 1, "b": 2}}}),
                json!({"outer": {"inner": {"b": 2, "a": 1}}}),
                true,
            ),
            // Arrays of objects
            (
                "array-of-objects",
                json!({"items": [{"x": 1, "y": 2}, {"x": 3, "y": 4}]}),
                json!({"items": [{"y": 2, "x": 1}, {"y": 4, "x": 3}]}),
                true,
            ),
            // Mixed values: null, bool, number, string
            (
                "mixed-leaves",
                json!({"n": null, "b": true, "num": 42, "s": "hello"}),
                json!({"s": "hello", "b": true, "n": null, "num": 42}),
                true,
            ),
            // Different string values → not equal
            (
                "different-string",
                json!({"x": "a"}),
                json!({"x": "b"}),
                false,
            ),
            // Different number → not equal
            ("different-number", json!({"x": 1}), json!({"x": 2}), false),
            // Different boolean → not equal
            (
                "different-bool",
                json!({"x": true}),
                json!({"x": false}),
                false,
            ),
            // null vs string → not equal
            (
                "null-vs-string",
                json!({"x": null}),
                json!({"x": "null"}),
                false,
            ),
            // Nested difference → not equal
            (
                "nested-diff",
                json!({"a": {"b": 1}}),
                json!({"a": {"b": 2}}),
                false,
            ),
            // Array ordering matters → not equal
            ("array-ordering", json!([1, 2, 3]), json!([3, 2, 1]), false),
            // Large escaped string
            (
                "large-string",
                json!({"data": "x".repeat(10000) + "\"escaped\"\n\t\\"}),
                json!({"data": "x".repeat(10000) + "\"escaped\"\n\t\\"}),
                true,
            ),
            // Large string differs at end
            (
                "large-string-diff",
                json!({"data": "x".repeat(10000) + "a"}),
                json!({"data": "x".repeat(10000) + "b"}),
                false,
            ),
            // Numeric equivalence battery. The legacy path serialised
            // numbers via serde_json, so `0`, `0.0`, and `-0.0` produced
            // distinct tokens `0`, `0.0`, `-0.0`. The previous
            // `Number::hash` impl routed integer 0 and float 0.0 through
            // `0.0f64.to_bits()` (colliding) and normalized `+0.0` /
            // `-0.0`. After the number-text fix above these cases
            // reclassify in line with legacy equality.
            (
                "int-zero-vs-float-zero",
                json!({"x": 0}),
                json!({"x": 0.0}),
                false,
            ),
            (
                "positive-zero-vs-negative-zero",
                json!({"x": 0.0}),
                json!({"x": -0.0}),
                false,
            ),
            (
                "int-zero-vs-negative-zero",
                json!({"x": 0}),
                json!({"x": -0.0}),
                false,
            ),
            (
                "same-float-text",
                json!({"x": 1.5}),
                json!({"x": 1.5}),
                true,
            ),
            (
                "different-float-text",
                json!({"x": 1.5}),
                json!({"x": 2.5}),
                false,
            ),
            (
                "int-vs-float-one",
                json!({"x": 1}),
                json!({"x": 1.0}),
                false,
            ),
            (
                "int-vs-negative-float",
                json!({"x": -1}),
                json!({"x": -1.0}),
                false,
            ),
            (
                "large-int-vs-large-float",
                json!({"x": 123456789012345_i64}),
                json!({"x": 123456789012345.0}),
                false,
            ),
        ];

        for (label, a, b, expect_equal) in cases {
            let stream_a = hash_value(a);
            let stream_b = hash_value(b);
            let legacy_a = legacy_hash(a);
            let legacy_b = legacy_hash(b);

            let stream_eq = stream_a == stream_b;
            let legacy_eq = legacy_a == legacy_b;

            assert_eq!(
                stream_eq, legacy_eq,
                "{label}: streaming ({stream_a} vs {stream_b}) and legacy ({legacy_a} vs {legacy_b}) must agree on equality"
            );
            assert_eq!(
                stream_eq, *expect_equal,
                "{label}: expected equal={expect_equal}, got streaming_eq={stream_eq}"
            );
        }
    }

    // ── Escalation order tests ───────────────────────────────────

    #[test]
    fn exact_repeat_takes_priority_over_no_progress() {
        // If tool+args are identical, exact_repeat fires before no_progress.
        let mut det = LoopDetector::new(config_with_repeats(3));
        let args = json!({"q": "same"});

        det.record("s", &args, "r");
        det.record("s", &args, "r");
        let r = det.record("s", &args, "r");
        match r {
            LoopDetectionResult::Warning(msg) => {
                assert!(msg.contains("identical arguments"));
            }
            other => panic!("expected exact-repeat Warning, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod preflight_tests {
    use super::*;
    #[test]
    fn preflight_refuses_the_next_repeat_without_mutating_completed_history() {
        let args = serde_json::json!({"command": "ssh target hostname"});
        let mut detector = LoopDetector::new(LoopDetectorConfig::default());
        for _ in 0..3 {
            detector.record("shell", &args, "connection refused");
        }
        assert!(matches!(
            detector.check_before_call("shell", &args),
            LoopDetectionResult::Block(_)
        ));
        assert_eq!(detector.window.len(), 3);
        assert_eq!(
            detector.check_before_call("shell", &serde_json::json!({"command":"different"})),
            LoopDetectionResult::Ok
        );
    }
    #[test]
    fn ping_pong_retention_does_not_widen_preflight_repeat_lookback() {
        let args = serde_json::json!({"path": "notes.txt"});
        let mut detector = LoopDetector::new(LoopDetectorConfig {
            window_size: 3,
            max_repeats: 4,
            ..Default::default()
        });

        // The ping-pong detector can keep four or more records, but the
        // configured three-call lookback could never reach this repeat cap.
        for _ in 0..8 {
            assert_eq!(
                detector.check_before_call("read", &args),
                LoopDetectionResult::Ok
            );
            assert_eq!(
                detector.record("read", &args, "same"),
                LoopDetectionResult::Ok
            );
        }
        assert_eq!(detector.window.len(), 8);
        assert_eq!(
            detector.check_before_call("read", &args),
            LoopDetectionResult::Ok
        );
    }

    #[test]
    fn disabled_detector_does_not_refuse_calls() {
        let mut detector = LoopDetector::new(LoopDetectorConfig {
            enabled: false,
            ..Default::default()
        });
        let args = serde_json::json!({"command":"x"});
        for _ in 0..8 {
            detector.record("shell", &args, "error");
        }
        assert_eq!(
            detector.check_before_call("shell", &args),
            LoopDetectionResult::Ok
        );
    }
}
