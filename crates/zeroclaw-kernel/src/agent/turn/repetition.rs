//! Per-turn evidence from completed dispatches. Only hashes survive a round.

use crate::agent::tool_execution::{CompletedToolExecution, ToolExecutionOutcome};
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use zeroclaw_tool_call_parser::ParsedToolCall;

const FAILURE_RECOVERY: &str = "turn-repeated-failure-recovery";

#[derive(Default)]
pub(crate) struct RepetitionGuard {
    last: Option<(Signature, bool)>,
    repeats: usize,
    warned_failure: Option<Signature>,
    success_advised: bool,
    exhausted: bool,
    undelivered: Vec<&'static str>,
}

#[derive(Default)]
pub(super) struct RepetitionDisposition {
    pub(super) message_key: Option<&'static str>,
    pub(super) close: bool,
}

pub(super) fn mark_advice_delivered(guard: Option<&std::sync::Mutex<RepetitionGuard>>) {
    if let Some(guard) = guard {
        guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .undelivered
            .clear();
    }
}

fn advice(key: &str) -> String {
    format!(
        "Loop detection, about the repeated tool calls in this turn, not the text above: {}",
        crate::i18n::get_required_cli_string(key)
    )
}

impl RepetitionGuard {
    pub(crate) fn is_exhausted(&self) -> bool {
        self.exhausted
    }

    pub(super) fn recovery_call_hash(&self) -> Option<u64> {
        self.warned_failure.map(|warned| warned.call)
    }

    /// Advice that no accepted reply has followed yet.
    pub(super) fn undelivered_advice(&self) -> Option<String> {
        self.undelivered
            .iter()
            .map(|key| advice(key))
            .reduce(|notes, note| format!("{notes}\n\n{note}"))
    }

    pub(super) fn observe_round(
        &mut self,
        calls: &[ParsedToolCall],
        outcomes: &[CompletedToolExecution],
        ignored: &HashSet<&str>,
        threshold: usize,
    ) -> RepetitionDisposition {
        let warned = self.warned_failure;
        let disposition = self.judge_round(calls, outcomes, ignored, threshold);
        // A failure warning that is still waiting is no longer true once the
        // failure it was about has cleared, and a new one takes its place.
        if self.warned_failure != warned || disposition.message_key == Some(FAILURE_RECOVERY) {
            self.undelivered.retain(|key| *key != FAILURE_RECOVERY);
        }
        // A round without advice does not take back what is still waiting.
        self.undelivered
            .extend(disposition.message_key.filter(|_| !disposition.close));
        disposition
    }

    fn judge_round(
        &mut self,
        calls: &[ParsedToolCall],
        outcomes: &[CompletedToolExecution],
        ignored: &HashSet<&str>,
        threshold: usize,
    ) -> RepetitionDisposition {
        let evidence: Vec<_> = calls
            .iter()
            .zip(outcomes)
            .filter_map(|(call, completed)| {
                let name = completed.executed_tool_name.as_deref()?;
                if ignored.contains(name) {
                    return None;
                }
                Some((
                    signature(name, &call.arguments, &completed.outcome),
                    completed.outcome.success,
                ))
            })
            .collect();

        // A warning raised in this batch cannot spend the recovery attempt.
        // Inspect the whole later batch before closing, so another completed
        // call that changed the approach or succeeded can recover the turn.
        if let Some(warned) = self.warned_failure {
            if evidence
                .iter()
                .any(|&(hash, success)| success || hash != warned)
            {
                self.warned_failure = None;
            } else if evidence.iter().any(|&(hash, _)| hash == warned) {
                self.exhausted = true;
                return RepetitionDisposition {
                    message_key: Some("turn-repeated-failure-exhausted"),
                    close: true,
                };
            }
        }

        let mut disposition = RepetitionDisposition::default();
        for (hash, success) in evidence {
            if self.last == Some((hash, success)) {
                self.repeats = self.repeats.saturating_add(1);
            } else {
                self.last = Some((hash, success));
                self.repeats = 1;
                self.warned_failure = None;
            }
            if self.repeats < threshold.max(1) {
                continue;
            }
            if success {
                if !self.success_advised {
                    self.success_advised = true;
                    disposition.message_key = Some("turn-repeated-success-advisory");
                }
            } else if self.warned_failure != Some(hash) {
                self.warned_failure = Some(hash);
                disposition.message_key = Some(FAILURE_RECOVERY);
            }
        }
        // A changed call later in the warning batch invalidates that warning.
        if disposition.message_key == Some(FAILURE_RECOVERY) && self.warned_failure.is_none() {
            disposition.message_key = None;
        }
        disposition
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Signature {
    call: u64,
    result: u64,
}

pub(super) fn call_signature(name: &str, arguments: &serde_json::Value) -> u64 {
    let mut args = arguments.clone();
    if crate::agent::is_runtime_approved_arg_tool(name)
        && let Some(args) = args.as_object_mut()
    {
        args.remove("approved");
    }
    let args = zeroclaw_tool_call_parser::canonicalize_json_for_tool_signature(&args);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    name.hash(&mut hasher);
    args.to_string().hash(&mut hasher);
    hasher.finish()
}

fn signature(
    name: &str,
    arguments: &serde_json::Value,
    outcome: &ToolExecutionOutcome,
) -> Signature {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    outcome.success.hash(&mut hasher);
    // Failed output is already credential-scrubbed by the executor. Hash the
    // outcome seen by the model instead of retaining raw remote error bodies.
    outcome.output.hash(&mut hasher);
    Signature {
        call: call_signature(name, arguments),
        result: hasher.finish(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advice_waits_through_rounds_that_have_none() {
        let mut guard = RepetitionGuard::default();
        let batch = |guard: &mut RepetitionGuard, paths: &[&str], success: bool, limit: usize| {
            let calls: Vec<_> = paths
                .iter()
                .map(|path| ParsedToolCall {
                    name: "file_read".into(),
                    arguments: serde_json::json!({ "path": path }),
                    tool_call_id: None,
                })
                .collect();
            let outcomes: Vec<_> = calls
                .iter()
                .map(|_| CompletedToolExecution {
                    outcome: ToolExecutionOutcome {
                        terminal_error: None,
                        output: "same".into(),
                        attachments: Vec::new(),
                        output_data: None,
                        success,
                        error_reason: None,
                        duration: std::time::Duration::ZERO,
                        receipt: None,
                    },
                    executed_tool_name: Some("file_read".into()),
                    loop_refused: false,
                })
                .collect();
            guard.observe_round(&calls, &outcomes, &HashSet::new(), limit);
            guard.undelivered.clone()
        };
        let round = |guard: &mut RepetitionGuard, path: &str, success: bool, times: usize| {
            batch(guard, &vec![path; times], success, 3)
        };
        let (success, failure) = ("turn-repeated-success-advisory", FAILURE_RECOVERY);
        assert_eq!(round(&mut guard, "a", true, 3), [success]);
        assert_eq!(round(&mut guard, "b", true, 1), [success]);
        assert_eq!(round(&mut guard, "c", false, 3), [success, failure]);
        // A failure warning goes once its failure has cleared: the call
        // succeeded, another one ran, or another failure took its place.
        assert_eq!(round(&mut guard, "c", true, 1), [success]);
        assert_eq!(round(&mut guard, "d", false, 3), [success, failure]);
        assert_eq!(round(&mut guard, "e", false, 1), [success]);
        assert_eq!(round(&mut guard, "f", false, 3), [success, failure]);
        assert_eq!(round(&mut guard, "g", false, 3), [success, failure]);
        // One batch can clear a failure and warn about the same one again.
        let again = batch(&mut guard, &["h", "g"], false, 1);
        assert_eq!(again, [success, failure]);

        let guard = std::sync::Mutex::new(guard);
        mark_advice_delivered(Some(&guard));
        assert!(guard.lock().unwrap().undelivered_advice().is_none());
    }
}
