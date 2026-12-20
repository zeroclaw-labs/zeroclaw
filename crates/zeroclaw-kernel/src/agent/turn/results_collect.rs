//! Results collection: build per-tool outputs (with receipts and truncation),
//! feed the pattern-based loop detector, and run the time-gated
//! identical-output abort.

use crate::agent::history::{append_or_merge_system_message, truncate_tool_result_with_metadata};
use crate::agent::loop_detector::LoopDetector;
use crate::agent::tool_execution::ToolExecutionOutcome;
use anyhow::Result;
use std::collections::HashSet;
use std::fmt::Write;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use zeroclaw_api::media::RenderedMarker;
use zeroclaw_api::turn_stop::{TurnStop, TurnStopCode};
use zeroclaw_config::schema::PacingConfig;
use zeroclaw_providers::ChatMessage;
use zeroclaw_tool_call_parser::ParsedToolCall;

/// One tool result of a round as it reaches history: the call id, the
/// verbatim model-facing text, and the attachments the tool declared for it.
/// Nothing is inferred from the text: a bare image path a tool printed is
/// text, not an attachment — the attachment-identity boundary, nothing in
/// tool text promoted unless the tool declared it.
#[derive(Debug, Clone)]
pub(crate) struct ToolRoundResult {
    pub(crate) tool_call_id: Option<String>,
    pub(crate) output: String,
    pub(crate) attachments: Vec<RenderedMarker>,
}

/// One round's collected tool results.
pub(crate) struct CollectedResults {
    /// Per-call results so native-mode history can emit one `role=tool`
    /// message per call with the correct ID, and prompt-mode history can
    /// aggregate the round's attachments into one count header.
    pub(crate) individual_results: Vec<ToolRoundResult>,
    /// XML `<tool_result>` blocks for prompt-mode history.
    pub(crate) tool_results: String,
    /// Concatenated non-ignored outputs feeding the identical-output hash.
    pub(crate) detection_relevant_output: String,
    /// Detector stop retained alongside results for ordinary closeout or Goal pairing.
    pub(crate) loop_stop: Option<TurnStop>,
}

/// Collect this round's tool results (upstream loop body, results-collection
/// section): feed the loop detector and retain any stop alongside results;
/// the caller owns closeout or pairing. Resolve declared attachments,
/// truncate, append receipts, and build the per-call and XML result forms.
#[allow(clippy::too_many_arguments)]
pub(crate) fn collect_tool_results(
    ordered_results: &[Option<(String, Option<String>, ToolExecutionOutcome)>],
    executed_calls: &[Option<ParsedToolCall>],
    history: &mut Vec<ChatMessage>,
    loop_detector: &mut LoopDetector,
    loop_ignore_tools: &HashSet<&str>,
    max_tool_result_chars: usize,
    collected_receipts: Option<&Mutex<Vec<String>>>,
    model: &str,
    iteration: usize,
    turn_id: &str,
) -> Result<CollectedResults> {
    use crate::agent::loop_detector::LoopDetectionResult;

    let mut tool_results = String::new();
    let mut individual_results: Vec<ToolRoundResult> = Vec::new();
    let mut detection_relevant_output = String::new();
    let mut loop_stop = None;
    // A terminal input request must still collect every result, but there is
    // no next model iteration to warn, recover or stop for repetition.
    let terminal_question = zeroclaw_goal::child_fence::pending_input().is_some();
    // Use enumerate *before* filter_map so result_index stays aligned with
    // tool_calls even when some ordered_results entries are None.
    for (result_index, (tool_name, tool_call_id, outcome)) in ordered_results
        .iter()
        .enumerate()
        .filter_map(|(i, opt)| opt.as_ref().map(|v| (i, v)))
    {
        if !terminal_question
            && let Some(call) = executed_calls.get(result_index).and_then(Option::as_ref)
            && !loop_ignore_tools.contains(call.name.as_str())
        {
            if outcome.success {
                detection_relevant_output.push_str(&outcome.output);
            }

            let args = &call.arguments;
            // Failed attempts also form retry loops; do not grant failures unlimited retries.
            let det_result = loop_detector.record(&call.name, args, &outcome.output);
            match det_result {
                crate::agent::loop_detector::LoopDetectionResult::Ok => {}
                crate::agent::loop_detector::LoopDetectionResult::Warning(ref msg) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_category(::zeroclaw_log::EventCategory::Tool)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(
                                ::serde_json::json!({"tool": tool_name, "msg": msg.to_string()})
                            ),
                        "loop detector warning"
                    );
                    append_or_merge_system_message(history, format!("[Loop Detection] {msg}"));
                }
                crate::agent::loop_detector::LoopDetectionResult::Block(ref msg) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_category(::zeroclaw_log::EventCategory::Tool)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(
                                ::serde_json::json!({"tool": tool_name, "msg": msg.to_string()})
                            ),
                        "loop detector blocked tool call"
                    );
                    // Equal output from different arguments is ambiguous (empty
                    // searches and successful silent commands). Keep that advisory;
                    // only an exact-repeat preflight refusal ends the tool phase.
                    if loop_stop.is_none()
                        && matches!(
                            loop_detector.check_before_call(&call.name, args),
                            LoopDetectionResult::Block(_)
                        )
                    {
                        loop_stop = Some(LoopDetectionResult::Block(msg.clone()));
                    }
                    // Retain the actual outcome for the tools-free closeout.
                    // We still continue the loop so the LLM sees the block feedback.
                    append_or_merge_system_message(
                        history,
                        format!("[Loop Detection — BLOCKED] {msg}"),
                    );
                }
                crate::agent::loop_detector::LoopDetectionResult::Break(msg) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_category(::zeroclaw_log::EventCategory::Tool)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "model": model,
                                "iteration": iteration + 1,
                                "tool": tool_name,
                                "message": msg,
                                "trace_id": turn_id,
                            })),
                        "loop_detector_circuit_breaker"
                    );
                    if !matches!(loop_stop, Some(LoopDetectionResult::Break(_))) {
                        loop_stop = Some(LoopDetectionResult::Break(msg.clone()));
                    }
                    append_or_merge_system_message(history, format!("[Loop Detection] {msg}"));
                }
            }
        }
        // Attachments are the tool's declarations alone: nothing in the
        // output text is promoted, so a shell result that prints an image
        // path stays text and attaches nothing.
        let attachments = outcome.attachments.clone();
        let truncation = truncate_tool_result_with_metadata(&outcome.output, max_tool_result_chars);
        if truncation.was_truncated() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_category(::zeroclaw_log::EventCategory::Tool)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "tool_call_id": tool_call_id,
                        "original_bytes": truncation.original_bytes,
                        "retained_bytes": truncation.retained_bytes,
                        "elided_bytes": truncation.elided_bytes,
                        "limit_bytes": max_tool_result_chars,
                    })),
                "tool_result_truncated"
            );
        }
        let mut result_output = truncation.output;
        // Append HMAC receipt to tool result when receipts are enabled
        if let Some(ref receipt) = outcome.receipt {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_category(::zeroclaw_log::EventCategory::Tool)
                    .with_attrs(::serde_json::json!({"tool": tool_name, "receipt": receipt})),
                "Tool receipt generated"
            );
            result_output = format!("{result_output}\n\n[receipt: {receipt}]");
            if let Some(store) = collected_receipts
                && let Ok(mut v) = store.lock()
            {
                v.push(format!("{tool_name}: {receipt}"));
            }
        }
        individual_results.push(ToolRoundResult {
            tool_call_id: tool_call_id.clone(),
            output: result_output.clone(),
            attachments,
        });
        let _ = writeln!(
            tool_results,
            "<tool_result name=\"{}\">\n{}\n</tool_result>",
            tool_name, result_output
        );
    }

    Ok(CollectedResults {
        individual_results,
        tool_results,
        detection_relevant_output,
        loop_stop: loop_stop.and_then(|reason| match reason {
            LoopDetectionResult::Block(reason) | LoopDetectionResult::Break(reason) => {
                Some(TurnStop::close_out(TurnStopCode::LoopDetector, reason))
            }
            _ => None,
        }),
    })
}

/// Time-gated identical-output abort (upstream loop body): when
/// `pacing.loop_detection_min_elapsed_secs` has elapsed, hash the
/// detection-relevant output and bail after 3+ consecutive identical rounds.
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_identical_output_abort(
    detection_relevant_output: &str,
    loop_started_at: Instant,
    pacing: &PacingConfig,
    consecutive_identical_outputs: &mut usize,
    last_tool_output_hash: &mut Option<u64>,
    model: &str,
    iteration: usize,
    turn_id: &str,
) -> Result<()> {
    let loop_detection_active = match pacing.loop_detection_min_elapsed_secs {
        Some(min_secs) => loop_started_at.elapsed() >= Duration::from_secs(min_secs),
        None => false, // disabled when not configured (backwards compatible)
    };

    if loop_detection_active && !detection_relevant_output.is_empty() {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        detection_relevant_output.hash(&mut hasher);
        let current_hash = hasher.finish();

        if *last_tool_output_hash == Some(current_hash) {
            *consecutive_identical_outputs += 1;
        } else {
            *consecutive_identical_outputs = 0;
            *last_tool_output_hash = Some(current_hash);
        }

        // Bail if we see 3+ consecutive identical tool outputs (clear runaway).
        if *consecutive_identical_outputs >= 3 {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_category(::zeroclaw_log::EventCategory::Tool)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "model": model,
                        "iteration": iteration + 1,
                        "consecutive_identical": *consecutive_identical_outputs,
                        "trace_id": turn_id,
                    })),
                "tool_loop_identical_output_abort"
            );
            return Err(TurnStop::close_out(
                TurnStopCode::IdenticalOutput,
                format!(
                    "Agent loop aborted: identical tool output detected {} consecutive times",
                    *consecutive_identical_outputs
                ),
            )
            .into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::loop_detector::{LoopDetector, LoopDetectorConfig};
    use crate::agent::tool_execution::ToolExecutionOutcome;
    use zeroclaw_api::turn_stop::turn_stop;
    use zeroclaw_tool_call_parser::ParsedToolCall;

    const RATE_LIMIT_ERR: &str = "Rate limit exceeded: too many actions in the last hour";

    fn outcome(output: &str, success: bool) -> ToolExecutionOutcome {
        ToolExecutionOutcome {
            output: output.to_string(),
            success,
            error_reason: if success {
                None
            } else {
                Some(output.to_string())
            },
            terminal_error: None,
            duration: Duration::from_millis(1),
            receipt: None,
            output_data: None,
            attachments: Vec::new(),
        }
    }

    /// Run one results-collection pass over `n` `file_read` calls that each use
    /// different args but return an identical `output` string, with the given
    /// `success` flag.
    fn run_with_limit(
        n: usize,
        output: &str,
        success: bool,
        max_tool_result_chars: usize,
    ) -> Result<(CollectedResults, Vec<ChatMessage>)> {
        let mut detector = LoopDetector::new(LoopDetectorConfig::default());
        let ignore: HashSet<&str> = HashSet::new();
        let mut history: Vec<ChatMessage> = Vec::new();
        let mut tool_calls: Vec<ParsedToolCall> = Vec::new();
        let mut ordered: Vec<Option<(String, Option<String>, ToolExecutionOutcome)>> = Vec::new();
        for i in 0..n {
            tool_calls.push(ParsedToolCall {
                name: "file_read".to_string(),
                arguments: serde_json::json!({ "path": format!("file_{i}.rs") }),
                tool_call_id: None,
            });
            ordered.push(Some((
                "file_read".to_string(),
                None,
                outcome(output, success),
            )));
        }
        let collected = collect_tool_results(
            &ordered,
            &tool_calls.iter().cloned().map(Some).collect::<Vec<_>>(),
            &mut history,
            &mut detector,
            &ignore,
            max_tool_result_chars,
            None,
            "test-model",
            0,
            "turn-test",
        )?;
        Ok((collected, history))
    }

    fn run(n: usize, output: &str, success: bool) -> Result<(CollectedResults, Vec<ChatMessage>)> {
        run_with_limit(n, output, success, 10_000)
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn truncation_emits_content_free_measurements() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();

        while rx.try_recv().is_ok() {}
        run_with_limit(1, &"x".repeat(100), true, 30).unwrap();

        let record = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                match rx.recv().await {
                    Ok(value)
                        if value.get("message").and_then(|v| v.as_str())
                            == Some("tool_result_truncated") =>
                    {
                        break value;
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        panic!("broadcast closed before truncation record arrived")
                    }
                }
            }
        })
        .await
        .expect("truncation record should arrive");

        let attrs = record.get("attributes").expect("record carries attributes");
        assert_eq!(
            attrs.get("original_bytes").and_then(|v| v.as_u64()),
            Some(100)
        );
        assert_eq!(
            attrs.get("retained_bytes").and_then(|v| v.as_u64()),
            Some(30)
        );
        assert_eq!(attrs.get("elided_bytes").and_then(|v| v.as_u64()), Some(70));
        assert_eq!(attrs.get("limit_bytes").and_then(|v| v.as_u64()), Some(30));

        assert!(
            attrs.get("output").is_none(),
            "logs must not retain tool output"
        );
    }

    #[test]
    fn failed_tool_results_do_not_trip_no_progress_breaker() {
        // Many failed reads (different paths, identical rate-limit error) must
        // NOT abort the turn: a recoverable rate-limit/budget error is not a
        // "no progress" exploration loop. Regression for the circuit breaker
        // firing on `file_read` "called N times ... identical results".
        assert!(run(8, RATE_LIMIT_ERR, false).is_ok());
    }

    #[test]
    fn successful_identical_results_block_but_do_not_abort_the_turn() {
        // Identical *successful* output across different args is ambiguous —
        // empty search results and idempotent reads look exactly like this — so
        // the detector blocks and feeds the model a system message, but the turn
        // survives. A genuinely stuck agent still ends at max_tool_iterations.
        let (_, history) = run(8, "byte-identical successful output", true)
            .expect("no-progress must not abort the turn");
        let blocked = history
            .iter()
            .filter(|m| m.content.contains("[Loop Detection — BLOCKED]"))
            .count();
        assert!(
            blocked > 0,
            "expected a BLOCKED system message, got history: {history:?}"
        );
    }

    #[test]
    fn no_progress_never_aborts_however_long_it_runs() {
        // The Block cap holds well past the old Break threshold.
        assert!(run(20, "identical successful output", true).is_ok());
    }

    fn run_hash_path(n: usize, output: &str, success: bool) -> Result<()> {
        // `Some(0)` => loop detection active immediately (`elapsed() >= 0s`).
        let pacing = PacingConfig {
            loop_detection_min_elapsed_secs: Some(0),
            ..PacingConfig::default()
        };
        let loop_started_at = Instant::now();
        let mut consecutive_identical_outputs = 0usize;
        let mut last_tool_output_hash: Option<u64> = None;
        let mut detector = LoopDetector::new(LoopDetectorConfig::default());
        let ignore: HashSet<&str> = HashSet::new();
        for iteration in 0..n {
            let mut history: Vec<ChatMessage> = Vec::new();
            let tool_calls = [ParsedToolCall {
                name: "file_read".to_string(),
                arguments: serde_json::json!({ "path": format!("file_{iteration}.rs") }),
                tool_call_id: None,
            }];
            let ordered = vec![Some((
                "file_read".to_string(),
                None,
                outcome(output, success),
            ))];
            let collected = collect_tool_results(
                &ordered,
                &tool_calls.iter().cloned().map(Some).collect::<Vec<_>>(),
                &mut history,
                &mut detector,
                &ignore,
                10_000,
                None,
                "test-model",
                iteration,
                "turn-test",
            )?;
            check_identical_output_abort(
                &collected.detection_relevant_output,
                loop_started_at,
                &pacing,
                &mut consecutive_identical_outputs,
                &mut last_tool_output_hash,
                "test-model",
                iteration,
                "turn-test",
            )?;
        }
        Ok(())
    }

    #[test]
    fn failed_identical_outputs_do_not_trip_hash_based_abort() {
        assert!(run_hash_path(8, RATE_LIMIT_ERR, false).is_ok());
    }

    #[test]
    fn shell_result_printing_an_image_path_declares_no_attachments() {
        // The attachment-identity boundary: nothing in a tool's output is
        // promoted to an attachment unless the tool declared it. A shell
        // result from `cat source.txt` that prints one existing PNG path
        // stays verbatim text with zero attachments.
        let temp = tempfile::tempdir().unwrap();
        let image = temp.path().join("quoted.png");
        std::fs::write(&image, [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n']).unwrap();
        let output = format!("source example: {}", image.display());

        let mut detector = LoopDetector::new(LoopDetectorConfig::default());
        let ignore: HashSet<&str> = HashSet::new();
        let mut history: Vec<ChatMessage> = Vec::new();
        let tool_calls = [ParsedToolCall {
            name: "shell".to_string(),
            arguments: serde_json::json!({ "command": "cat source.txt" }),
            tool_call_id: None,
        }];
        let ordered = vec![Some(("shell".to_string(), None, outcome(&output, true)))];
        let collected = collect_tool_results(
            &ordered,
            &tool_calls.iter().cloned().map(Some).collect::<Vec<_>>(),
            &mut history,
            &mut detector,
            &ignore,
            10_000,
            None,
            "test-model",
            0,
            "turn-test",
        )
        .unwrap();

        assert_eq!(collected.individual_results.len(), 1);
        let result = &collected.individual_results[0];
        assert!(
            result.attachments.is_empty(),
            "a bare image path in tool text must not become an attachment"
        );
        assert_eq!(result.output, output, "the tool text stays verbatim");
        assert!(
            collected
                .tool_results
                .contains(&image.display().to_string()),
            "the path stays visible to the model as text"
        );
    }

    #[test]
    fn loop_detector_break_carries_a_typed_stop() {
        // Identical calls stop the loop while retaining their results.
        let mut detector = LoopDetector::new(LoopDetectorConfig::default());
        let ignore: HashSet<&str> = HashSet::new();
        let mut history: Vec<ChatMessage> = Vec::new();
        let mut tool_calls: Vec<ParsedToolCall> = Vec::new();
        let mut ordered: Vec<Option<(String, Option<String>, ToolExecutionOutcome)>> = Vec::new();
        for _ in 0..6 {
            tool_calls.push(ParsedToolCall {
                name: "shell".to_string(),
                arguments: serde_json::json!({ "command": "ls" }),
                tool_call_id: None,
            });
            ordered.push(Some(("shell".to_string(), None, outcome("same", true))));
        }
        let collected = collect_tool_results(
            &ordered,
            &tool_calls.iter().cloned().map(Some).collect::<Vec<_>>(),
            &mut history,
            &mut detector,
            &ignore,
            10_000,
            None,
            "test-model",
            0,
            "turn-test",
        )
        .expect("completed tool outcomes must be retained");
        assert_eq!(
            collected.loop_stop.unwrap().code,
            TurnStopCode::LoopDetector
        );
        assert_eq!(collected.individual_results.len(), 6);
        assert!(collected.tool_results.contains("same"));
    }

    #[test]
    fn deferred_loop_break_preserves_every_completed_goal_tool_result() {
        let mut detector = LoopDetector::new(LoopDetectorConfig::default());
        let mut history = Vec::new();
        let tool_calls: Vec<_> = (0..6)
            .map(|i| ParsedToolCall {
                name: "fixture_tool".into(),
                arguments: serde_json::json!({}),
                tool_call_id: Some(format!("call-{i}")),
            })
            .collect();
        let ordered: Vec<_> = tool_calls
            .iter()
            .zip(0..)
            .map(|(call, i)| {
                Some((
                    call.name.clone(),
                    call.tool_call_id.clone(),
                    outcome(&format!("executed output {i}"), true),
                ))
            })
            .collect();
        let collected = collect_tool_results(
            &ordered,
            &tool_calls.iter().cloned().map(Some).collect::<Vec<_>>(),
            &mut history,
            &mut detector,
            &HashSet::new(),
            10_000,
            None,
            "test-model",
            0,
            "turn-test",
        )
        .expect("the detector must not interrupt this already-executed batch");
        let stop = collected.loop_stop.expect("the detector must still stop");
        assert_eq!(stop.code, TurnStopCode::LoopDetector);
        assert!(stop.detail.contains("5 times consecutively"));
        assert_eq!(collected.individual_results.len(), tool_calls.len());
        for (i, (actual, call)) in collected
            .individual_results
            .iter()
            .zip(tool_calls)
            .enumerate()
        {
            assert_eq!(actual.tool_call_id, call.tool_call_id);
            assert_eq!(actual.output, format!("executed output {i}"));
            assert!(collected.tool_results.contains(&actual.output));
        }
    }

    #[test]
    fn identical_output_abort_carries_a_typed_stop() {
        let err = run_hash_path(8, "byte-identical successful output", true)
            .expect_err("identical successful output must abort");
        assert_eq!(
            turn_stop(&err).expect("abort must be typed").code,
            TurnStopCode::IdenticalOutput
        );
        assert!(
            err.to_string()
                .starts_with("Agent loop aborted: identical tool output detected"),
            "the message must not change: {err}"
        );
    }

    #[test]
    fn a_plain_error_stays_untyped_for_the_string_fallback() {
        assert!(turn_stop(&anyhow::Error::msg("upstream returned 500")).is_none());
    }
    #[test]
    fn repeated_failures_close_out_and_retain_every_result() {
        let calls: Vec<_> = (0..4)
            .map(|_| ParsedToolCall {
                name: "shell".into(),
                arguments: serde_json::json!({"command":"ssh target hostname"}),
                tool_call_id: None,
            })
            .collect();
        let outcomes: Vec<_> = (0..4)
            .map(|_| Some(("shell".into(), None, outcome("connection refused", false))))
            .collect();
        let collected = collect_tool_results(
            &outcomes,
            &calls.iter().cloned().map(Some).collect::<Vec<_>>(),
            &mut Vec::new(),
            &mut LoopDetector::new(Default::default()),
            &HashSet::new(),
            10000,
            None,
            "test",
            0,
            "turn-test",
        )
        .expect("failed outcomes preserved");
        assert_eq!(
            collected.loop_stop.unwrap().code,
            TurnStopCode::LoopDetector
        );
        assert_eq!(collected.individual_results.len(), 4);
        assert!(collected.detection_relevant_output.is_empty());
    }
    #[test]
    fn silent_distinct_commands_are_advisory_not_a_terminal_loop() {
        let calls: Vec<_> = (0..8)
            .map(|index| ParsedToolCall {
                name: "shell".into(),
                arguments: serde_json::json!({"command":format!("check-{index}")}),
                tool_call_id: None,
            })
            .collect();
        let outcomes: Vec<_> = (0..8)
            .map(|_| Some(("shell".into(), None, outcome("(no output)", true))))
            .collect();
        let collected = collect_tool_results(
            &outcomes,
            &calls.iter().cloned().map(Some).collect::<Vec<_>>(),
            &mut Vec::new(),
            &mut LoopDetector::new(Default::default()),
            &HashSet::new(),
            10000,
            None,
            "test",
            0,
            "turn-test",
        )
        .expect("silent results retained");
        assert!(
            collected.loop_stop.is_none(),
            "different commands with equal output do not prove a loop"
        );
        assert_eq!(collected.individual_results.len(), 8);
    }

    #[test]
    fn skipped_results_do_not_advance_the_execution_detector() {
        let call = ParsedToolCall {
            name: "file_read".into(),
            arguments: serde_json::json!({"path":"same"}),
            tool_call_id: None,
        };
        let ordered: Vec<_> = (0..4)
            .map(|_| Some(("file_read".into(), None, outcome("same", true))))
            .collect();
        let mut detector = LoopDetector::new(LoopDetectorConfig::default());
        let collected = collect_tool_results(
            &ordered,
            &[Some(call.clone()), None, None, None],
            &mut Vec::new(),
            &mut detector,
            &HashSet::new(),
            10000,
            None,
            "test",
            0,
            "turn-test",
        )
        .unwrap();
        assert!(collected.loop_stop.is_none());
        assert_eq!(collected.individual_results.len(), 4);
        assert!(matches!(
            detector.check_before_call(&call.name, &call.arguments),
            crate::agent::loop_detector::LoopDetectionResult::Ok
        ));
    }
}
