//! Scripted providers deliberately disregard correction to prove containment
//! at the same Agent APIs consumed by embedded callers and ACP.

#![cfg(test)]

use super::*;
use zeroclaw_api::model_provider::ConversationMessage;

type Requests = Arc<parking_lot::Mutex<Vec<Vec<ChatMessage>>>>;

struct RecordingProvider {
    scripted: ScriptedProvider,
    requests: Requests,
    /// Queues one steering message while serving this 1-based request.
    steering: Option<(mpsc::Sender<crate::agent::SteeringInput>, usize)>,
}

impl zeroclaw_api::attribution::Attributable for RecordingProvider {
    fn role(&self) -> zeroclaw_api::attribution::Role {
        zeroclaw_api::attribution::Attributable::role(&self.scripted)
    }
    fn alias(&self) -> &str {
        "loop-recovery-test"
    }
}

#[async_trait]
impl ModelProvider for RecordingProvider {
    async fn chat_with_system(
        &self,
        system: Option<&str>,
        message: &str,
        model: &str,
        temperature: Option<f64>,
    ) -> Result<String> {
        self.scripted
            .chat_with_system(system, message, model, temperature)
            .await
    }

    async fn chat(
        &self,
        request: ChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
    ) -> Result<ChatResponse> {
        let request_number = {
            let mut requests = self.requests.lock();
            requests.push(request.messages.to_vec());
            requests.len()
        };
        if let Some((steering, steer_at)) = &self.steering
            && request_number == *steer_at
        {
            steering
                .send("continue working".into())
                .await
                .expect("queue steering");
        }
        self.scripted.chat(request, model, temperature).await
    }
}

struct OutcomeTool {
    name: &'static str,
    calls: Arc<AtomicUsize>,
    recover_at: Option<usize>,
    changing_output: bool,
    success: bool,
    return_error: bool,
}

zeroclaw_api::tool_attribution!(OutcomeTool, zeroclaw_api::attribution::ToolKind::Plugin);

#[async_trait]
impl Tool for OutcomeTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "scripted fetch"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    async fn execute(&self, args: serde_json::Value) -> Result<crate::tools::ToolResult> {
        let attempt = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if self.return_error {
            anyhow::bail!("failed fetch");
        }
        let success =
            self.success || self.recover_at == Some(attempt) || args["url"] == "alternate";
        Ok(crate::tools::ToolResult {
            success,
            output: if self.changing_output {
                format!("result {attempt}")
            } else {
                "same result".into()
            }
            .into(),
            error: (!success).then(|| "failed fetch".into()),
        })
    }
}

fn script(rounds: usize) -> Vec<ChatResponse> {
    (0..rounds)
        .map(|round| tool_response(vec![tool_call(&format!("fetch-{round}"), "fetch")]))
        .collect()
}

fn agent_for(
    responses: Vec<ChatResponse>,
    tool: OutcomeTool,
    pacing: Option<zeroclaw_config::schema::PacingConfig>,
) -> (TestAgent, Requests) {
    agent_for_with_steering(responses, tool, pacing, None)
}

fn agent_for_with_steering(
    responses: Vec<ChatResponse>,
    tool: OutcomeTool,
    pacing: Option<zeroclaw_config::schema::PacingConfig>,
    steering: Option<(mpsc::Sender<crate::agent::SteeringInput>, usize)>,
) -> (TestAgent, Requests) {
    let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let mut agent = build_agent(
        Box::new(RecordingProvider {
            scripted: ScriptedProvider::new(responses),
            requests: Arc::clone(&requests),
            steering,
        }),
        vec![Box::new(tool)],
    );
    if let Some(pacing) = pacing {
        let config = Config {
            pacing,
            ..Config::default()
        };
        agent.provider_switch_config = Some(ProviderSwitchConfig {
            config: Some(Arc::new(config)),
            ..ProviderSwitchConfig::default()
        });
    }
    (agent, requests)
}

fn failing(calls: &Arc<AtomicUsize>) -> OutcomeTool {
    OutcomeTool {
        name: "fetch",
        calls: Arc::clone(calls),
        recover_at: None,
        changing_output: false,
        success: false,
        return_error: false,
    }
}

#[derive(Default)]
struct HookCounts {
    before: AtomicUsize,
    after: AtomicUsize,
    abandoned: AtomicUsize,
    started_ids: parking_lot::Mutex<Vec<String>>,
    completed_ids: parking_lot::Mutex<Vec<String>>,
    abandoned_ids: parking_lot::Mutex<Vec<String>>,
}

struct TestHook {
    counts: Arc<HookCounts>,
    cancel: bool,
}

#[async_trait]
impl crate::hooks::HookHandler for TestHook {
    fn name(&self) -> &str {
        "loop-recovery-test"
    }
    async fn before_tool_call(
        &self,
        name: String,
        args: serde_json::Value,
    ) -> crate::hooks::HookResult<(String, serde_json::Value)> {
        self.counts.before.fetch_add(1, Ordering::SeqCst);
        if self.cancel {
            crate::hooks::HookResult::Cancel("policy denied".into())
        } else {
            crate::hooks::HookResult::Continue((name, args))
        }
    }
    async fn before_tool_call_with_context(
        &self,
        context: &crate::hooks::ToolCallHookContext,
        name: String,
        args: serde_json::Value,
    ) -> crate::hooks::HookResult<(String, serde_json::Value)> {
        self.counts
            .started_ids
            .lock()
            .push(context.invocation_id().to_owned());
        self.before_tool_call(name, args).await
    }
    async fn on_after_tool_call_with_context(
        &self,
        context: &crate::hooks::ToolCallHookContext,
        tool: &str,
        result: &crate::tools::ToolResult,
        duration: std::time::Duration,
    ) {
        self.counts
            .completed_ids
            .lock()
            .push(context.invocation_id().to_owned());
        self.on_after_tool_call(tool, result, duration).await;
    }
    async fn on_after_tool_call(
        &self,
        _tool: &str,
        _result: &crate::tools::ToolResult,
        _duration: std::time::Duration,
    ) {
        self.counts.after.fetch_add(1, Ordering::SeqCst);
    }
    async fn on_tool_call_abandoned(
        &self,
        context: &crate::hooks::ToolCallHookContext,
        _tool: &str,
    ) {
        self.counts
            .abandoned_ids
            .lock()
            .push(context.invocation_id().to_owned());
        self.counts.abandoned.fetch_add(1, Ordering::SeqCst);
    }
}

fn attach_hook(agent: &mut Agent, counts: &Arc<HookCounts>, cancel: bool) {
    let mut runner = crate::hooks::HookRunner::new();
    runner.register(Box::new(TestHook {
        counts: Arc::clone(counts),
        cancel,
    }));
    agent.hook_runner = Some(Arc::new(runner));
}

async fn run(agent: &mut Agent, streamed: bool) -> (String, Vec<TurnEvent>) {
    if streamed {
        let (tx, mut rx) = mpsc::channel(256);
        let result = agent
            .turn_streamed_with_steering_state("fetch it", tx, None, None)
            .await
            .expect("streamed turn completes");
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        (result.response, events)
    } else {
        (
            agent.turn("fetch it").await.expect("turn completes"),
            Vec::new(),
        )
    }
}

const NOTE: &str = "Loop detection";

/// Take the loop note off the newest input of a request and return it.
fn split_note(request: &[ChatMessage]) -> (Vec<ChatMessage>, Option<String>) {
    let mut request = request.to_vec();
    let last = request.last_mut().expect("a request has messages");
    let Some(at) = last.content.find(NOTE) else {
        return (request, None);
    };
    assert_eq!(last.content.matches(NOTE).count(), 1, "one note a request");
    let note;
    if last.role == "tool" {
        let mut envelope: serde_json::Value =
            serde_json::from_str(&last.content).expect("the envelope still parses");
        let text = envelope["content"].as_str().unwrap();
        let (result, tail) = text.split_at(text.find(NOTE).unwrap());
        note = tail.to_string();
        envelope["content"] = result.strip_suffix("\n\n").unwrap().into();
        last.content = envelope.to_string();
    } else {
        note = last.content.split_off(at);
        last.content = last.content.strip_suffix("\n\n").unwrap().into();
    }
    (request, Some(note))
}

fn requests_with_a_note(requests: &Requests) -> Vec<usize> {
    let requests = requests.lock();
    (0..requests.len())
        .filter(|index| split_note(&requests[*index]).1.is_some())
        .collect()
}

/// Apart from a note at its very end, each request must repeat the one before
/// it unchanged and only add to the end. That is what lets a provider's prefix
/// cache reuse the conversation. Returns each request's note.
fn assert_only_appended(requests: &[Vec<ChatMessage>]) -> Vec<Option<String>> {
    let (requests, notes): (Vec<_>, Vec<_>) =
        requests.iter().map(|request| split_note(request)).unzip();
    for (index, pair) in requests.windows(2).enumerate() {
        assert!(pair[1].len() > pair[0].len());
        for (position, (before, after)) in pair[0].iter().zip(&pair[1]).enumerate() {
            assert!(
                before.role == after.role && before.content == after.content,
                "request {} changed message {position} ({}) of the one before it",
                index + 2,
                before.role
            );
        }
    }
    assert!(
        requests
            .iter()
            .flatten()
            .all(|message| !message.content.contains(NOTE)),
        "a note is only ever at the end of a request"
    );
    notes
}

fn result_ids(agent: &Agent) -> Vec<String> {
    agent
        .history
        .iter()
        .flat_map(|message| match message {
            ConversationMessage::ToolResults(results) => results
                .iter()
                .map(|result| result.tool_call_id.clone())
                .collect(),
            _ => Vec::new(),
        })
        .collect()
}

#[tokio::test]
async fn repeated_failures_close_both_agent_apis_after_correction_and_preserve_pairs() {
    for streamed in [false, true] {
        for return_error in [false, true] {
            let calls = Arc::new(AtomicUsize::new(0));
            let mut tool = failing(&calls);
            tool.return_error = return_error;
            let (mut agent, requests) = agent_for(script(8), tool, Some(Default::default()));
            let (response, events) = run(&mut agent, streamed).await;
            assert_eq!(calls.load(Ordering::SeqCst), 4);
            let correction = crate::i18n::get_required_cli_string("turn-repeated-failure-recovery");
            let stop = crate::i18n::get_required_cli_string("turn-repeated-failure-exhausted");
            let requests = requests.lock();
            assert_eq!(requests.len(), 4, "no summary request after exhaustion");
            assert!(requests[..3].iter().all(|request| {
                request
                    .iter()
                    .all(|message| !message.content.contains(&correction))
            }));
            let notes = assert_only_appended(&requests);
            assert!(notes[..3].iter().all(Option::is_none));
            assert!(notes[3].as_ref().unwrap().contains(&correction));
            assert!(
                !format!("{:?}", agent.history).contains(NOTE),
                "the note is not saved"
            );
            assert!(response.contains(&stop));
            assert_eq!(
                result_ids(&agent.agent),
                ["fetch-0", "fetch-1", "fetch-2", "fetch-3"]
            );
            if streamed {
                let started: Vec<_> = events
                    .iter()
                    .filter_map(|event| {
                        if let TurnEvent::ToolCall { id, .. } = event {
                            Some(id)
                        } else {
                            None
                        }
                    })
                    .collect();
                let completed: Vec<_> = events
                    .iter()
                    .filter_map(|event| {
                        if let TurnEvent::ToolResult { id, .. } = event {
                            Some(id)
                        } else {
                            None
                        }
                    })
                    .collect();
                assert_eq!(started, completed);
                assert_eq!(completed.len(), 4);
                assert!(events.iter().any(
                    |event| matches!(event, TurnEvent::Chunk { delta } if delta.contains(&stop))
                ));
            }
        }
    }
}

#[tokio::test]
async fn warning_batch_does_not_consume_recovery_and_final_batch_results_survive() {
    for parallel in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        let responses = vec![
            tool_response(
                (0..5)
                    .map(|i| tool_call(&format!("burst-{i}"), "fetch"))
                    .collect(),
            ),
            tool_response(vec![
                tool_call("last", "fetch"),
                tool_call("extra-1", "fetch"),
                tool_call("extra-2", "fetch"),
            ]),
            text_response("must not be requested"),
        ];
        let (mut agent, requests) = agent_for(responses, failing(&calls), Some(Default::default()));
        agent.config.resolved.parallel_tools = parallel;
        let counts = Arc::new(HookCounts::default());
        attach_hook(&mut agent, &counts, false);
        let (response, events) = run(&mut agent, true).await;
        assert_eq!(calls.load(Ordering::SeqCst), 6);
        assert_eq!(requests.lock().len(), 2);
        assert!(response.contains(&crate::i18n::get_required_cli_string(
            "turn-repeated-failure-exhausted"
        )));
        assert_eq!(
            result_ids(&agent.agent).len(),
            8,
            "skipped recovery calls retain paired synthetic results"
        );
        assert_eq!(counts.before.load(Ordering::SeqCst), 8);
        assert_eq!(counts.after.load(Ordering::SeqCst), 6);
        assert_eq!(counts.abandoned.load(Ordering::SeqCst), 2);
        let skipped = crate::i18n::get_required_cli_string("turn-repeated-failure-retry-skipped");
        assert_eq!(
            events
                .iter()
                .filter(|event| {
                    matches!(event, TurnEvent::ToolResult { output, .. } if output == &skipped)
                })
                .count(),
            2
        );
    }
}

#[tokio::test]
async fn recovery_retry_changed_url_and_other_useful_batch_work_continue() {
    for streamed in [false, true] {
        for parallel in [false, true] {
            for scenario in [0, 1, 2] {
                let calls = Arc::new(AtomicUsize::new(0));
                let mut responses = script(4);
                let mut tool = failing(&calls);
                if scenario == 0 {
                    tool.recover_at = Some(4);
                } else {
                    let mut alternate = tool_call("alternate", "fetch");
                    alternate.arguments = serde_json::json!({"url":"alternate"}).to_string();
                    if scenario == 1 {
                        responses[3] = tool_response(vec![alternate]);
                    } else {
                        responses[3].tool_calls.push(tool_call("extra", "fetch"));
                        responses[3].tool_calls.push(alternate);
                    }
                }
                responses.push(text_response("recovered"));
                let (mut agent, requests) = agent_for(responses, tool, Some(Default::default()));
                agent.config.resolved.parallel_tools = parallel;
                let counts = Arc::new(HookCounts::default());
                attach_hook(&mut agent, &counts, false);
                let (response, _) = run(&mut agent, streamed).await;
                // A skipped middle call must not donate its hook identity to
                // the useful call after it. Every admitted identity settles once.
                let mut terminal_ids = counts.completed_ids.lock().clone();
                terminal_ids.extend(counts.abandoned_ids.lock().iter().cloned());
                terminal_ids.sort();
                let mut started_ids = counts.started_ids.lock().clone();
                started_ids.sort();
                assert_eq!(terminal_ids, started_ids);
                assert_eq!(
                    counts.abandoned.load(Ordering::SeqCst),
                    usize::from(scenario == 2)
                );
                assert!(response.ends_with("recovered"));
                assert!(!response.contains(&crate::i18n::get_required_cli_string(
                    "turn-repeated-failure-exhausted"
                )));
                assert_eq!(requests.lock().len(), 5);
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    if scenario == 2 { 5 } else { 4 }
                );
            }
        }
    }
}

#[tokio::test]
async fn successful_polling_is_advisory_and_changing_results_continue() {
    for changing_output in [false, true] {
        for streamed in [false, true] {
            let calls = Arc::new(AtomicUsize::new(0));
            let mut responses = script(6);
            responses.push(text_response("poll complete"));
            let mut tool = failing(&calls);
            tool.success = true;
            tool.changing_output = changing_output;
            let (mut agent, requests) = agent_for(
                responses,
                tool,
                Some(zeroclaw_config::schema::PacingConfig {
                    loop_detection_min_elapsed_secs: Some(0),
                    ..Default::default()
                }),
            );
            let (response, _) = run(&mut agent, streamed).await;
            let advisory = crate::i18n::get_required_cli_string("turn-repeated-success-advisory");
            assert_eq!(
                response.matches(&advisory).count(),
                usize::from(!changing_output)
            );
            assert!(response.ends_with("poll complete"));
            assert_eq!(calls.load(Ordering::SeqCst), 6);
            let requests = requests.lock();
            assert_eq!(requests.len(), 7);
            let notes = assert_only_appended(&requests);
            assert_eq!(
                notes.iter().flatten().count(),
                usize::from(!changing_output)
            );
            if !changing_output {
                assert!(notes[3].as_ref().unwrap().contains(&advisory));
            }
        }
    }
}

#[tokio::test]
async fn disabled_and_standalone_pacing_preserve_chains_and_live_policy_refreshes_next_turn() {
    for streamed in [false, true] {
        for standalone in [false, true] {
            let calls = Arc::new(AtomicUsize::new(0));
            let mut responses = script(5);
            responses.push(text_response("done"));
            responses.extend(script(8));
            let disabled = zeroclaw_config::schema::PacingConfig {
                loop_detection_enabled: false,
                ..Default::default()
            };
            let (mut agent, requests) = agent_for(
                responses,
                failing(&calls),
                (!standalone).then_some(disabled.clone()),
            );
            let live = zeroclaw_config::live::LiveConfig::new(Config {
                pacing: disabled,
                ..Config::default()
            });
            if !standalone {
                agent.provider_switch_config.as_mut().unwrap().live_config = Some(live.handle());
            }
            assert_eq!(run(&mut agent, streamed).await.0, "done");
            assert_eq!(calls.load(Ordering::SeqCst), 5);
            if !standalone {
                let mut updated = live.snapshot();
                updated.pacing.loop_detection_enabled = true;
                live.publish(live.next_revision().unwrap(), updated)
                    .unwrap();
                let response = run(&mut agent, streamed).await.0;
                assert!(response.contains(&crate::i18n::get_required_cli_string(
                    "turn-repeated-failure-exhausted"
                )));
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    9,
                    "fresh turn gets a fresh recovery budget"
                );
                assert_eq!(requests.lock().len(), 10);
            }
        }
    }
}

#[tokio::test]
async fn hook_approval_and_unavailable_results_do_not_count_as_executed_failures() {
    for streamed in [false, true] {
        for exclusion in ["hook", "approval", "unavailable"] {
            let calls = Arc::new(AtomicUsize::new(0));
            // Approval has its own prompt-repeat guard. One denial with a
            // threshold of one proves it cannot trigger execution recovery.
            let rounds = if exclusion == "approval" { 1 } else { 5 };
            let mut responses = script(rounds);
            if exclusion == "unavailable" {
                for response in &mut responses {
                    response.tool_calls[0].name = "missing".into();
                }
            }
            responses.push(text_response("done"));
            let (mut agent, requests) = agent_for(
                responses,
                failing(&calls),
                Some(zeroclaw_config::schema::PacingConfig {
                    loop_detection_max_repeats: 1,
                    ..Default::default()
                }),
            );
            let counts = Arc::new(HookCounts::default());
            if exclusion == "hook" {
                attach_hook(&mut agent, &counts, true);
            }
            if exclusion == "approval" {
                let profile = zeroclaw_config::schema::RiskProfileConfig {
                    level: crate::security::AutonomyLevel::Full,
                    always_ask: vec!["fetch".into()],
                    ..Default::default()
                };
                agent.approval_manager = Some(Arc::new(
                    crate::approval::ApprovalManager::for_non_interactive(&profile),
                ));
            }
            let (response, _) = run(&mut agent, streamed).await;
            assert_eq!(
                response, "done",
                "{exclusion} does not emit repetition correction"
            );
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert_eq!(requests.lock().len(), rounds + 1);
            assert_eq!(result_ids(&agent.agent).len(), rounds);
            if exclusion == "hook" {
                assert_eq!(counts.abandoned.load(Ordering::SeqCst), rounds);
                assert_eq!(counts.after.load(Ordering::SeqCst), 0);
            }
        }
    }
}

#[tokio::test]
async fn streaming_exhaustion_is_terminal_despite_queued_steering() {
    let calls = Arc::new(AtomicUsize::new(0));
    let (steer_tx, mut steer_rx) = mpsc::channel(4);
    // Queued while the final identical retry is in flight, so it is
    // pending when that retry exhausts recovery.
    let (mut agent, requests) = agent_for_with_steering(
        script(8),
        failing(&calls),
        Some(Default::default()),
        Some((steer_tx, 4)),
    );
    let (tx, _rx) = mpsc::channel(256);
    let result = agent
        .turn_streamed_with_steering_state("fetch it", tx, None, Some(&mut steer_rx))
        .await
        .expect("recoverable exhaustion completes");
    assert!(
        result
            .response
            .contains(&crate::i18n::get_required_cli_string(
                "turn-repeated-failure-exhausted"
            ))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    assert_eq!(
        requests.lock().len(),
        4,
        "queued steering cannot restart an exhausted turn"
    );
    assert_eq!(steer_rx.try_recv().unwrap().text(), "continue working");
}

#[tokio::test]
async fn steering_reentry_preserves_advisory_and_failed_recovery_evidence() {
    for success in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut responses = script(6);
        responses.push(text_response("done"));
        let mut tool = failing(&calls);
        tool.success = success;
        // Queued during the third identical call: the loop yields after that
        // round with the advisory or correction already issued, and the
        // Agent reenters the loop with the steering message.
        let (steer_tx, mut steer_rx) = mpsc::channel(4);
        let (mut agent, requests) = agent_for_with_steering(
            responses,
            tool,
            Some(Default::default()),
            Some((steer_tx, 3)),
        );
        let (tx, _rx) = mpsc::channel(256);
        let result = agent
            .turn_streamed_with_steering_state("fetch it", tx, None, Some(&mut steer_rx))
            .await
            .expect("steered turn completes");
        assert!(
            requests.lock()[3]
                .iter()
                .any(|message| message.content.contains("continue working")),
            "steering reentered before the fourth request"
        );
        let key = if success {
            "turn-repeated-success-advisory"
        } else {
            "turn-repeated-failure-recovery"
        };
        let (_, note) = split_note(&requests.lock()[3]);
        assert!(
            note.is_some_and(|note| note.contains(&crate::i18n::get_required_cli_string(key))),
            "the note is not lost to the steering message"
        );
        assert_eq!(requests_with_a_note(&requests), [3], "and is sent once");
        if success {
            assert_eq!(calls.load(Ordering::SeqCst), 6);
            let advisory = crate::i18n::get_required_cli_string("turn-repeated-success-advisory");
            assert_eq!(
                result.response.matches(&advisory).count(),
                1,
                "one advisory for the API turn"
            );
            assert_eq!(requests.lock().len(), 7);
        } else {
            assert_eq!(
                calls.load(Ordering::SeqCst),
                4,
                "reentry does not replenish recovery"
            );
            assert!(
                result
                    .response
                    .contains(&crate::i18n::get_required_cli_string(
                        "turn-repeated-failure-exhausted"
                    ))
            );
            assert_eq!(requests.lock().len(), 4);
        }
    }
}

#[tokio::test]
async fn a_note_stays_pending_until_a_reply_is_accepted() {
    // The fourth reply is malformed and rejected, so the note goes out again
    // with the retry, whether or not steering ends the run in between.
    for steered in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut responses = script(3);
        responses.push(text_response(
            r#"{"toolcalls":[{"name":"fetch","arguments":{"value":"X"}}]}"#,
        ));
        responses.push(text_response("done"));
        let (steer_tx, mut steer_rx) = mpsc::channel(4);
        let (mut agent, requests) = agent_for_with_steering(
            responses,
            failing(&calls),
            Some(Default::default()),
            steered.then_some((steer_tx, 4)),
        );
        let (tx, _rx) = mpsc::channel(256);
        let result = agent
            .turn_streamed_with_steering_state("fetch it", tx, None, Some(&mut steer_rx))
            .await
            .expect("the retry completes the turn");
        assert!(result.response.ends_with("done"), "{}", result.response);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(requests.lock().len(), 5);
        assert_eq!(requests_with_a_note(&requests), [3, 4], "{steered}");
    }
}

#[tokio::test]
async fn only_a_summary_that_carried_the_note_delivers_it() {
    /// Sends the final summary as one system message, which a note cannot join.
    struct FoldSummary;
    #[async_trait]
    impl crate::hooks::HookHandler for FoldSummary {
        fn name(&self) -> &str {
            "fold-summary"
        }
        async fn before_llm_call(
            &self,
            messages: &mut Vec<ChatMessage>,
            _model: &mut String,
        ) -> crate::hooks::HookResult<()> {
            if messages
                .last()
                .is_some_and(|m| m.content.contains("exceeded maximum tool iterations"))
            {
                let text: Vec<_> = messages.drain(..).map(|m| m.content).collect();
                messages.push(ChatMessage::system(text.join("\n")));
            }
            crate::hooks::HookResult::Continue(())
        }
    }

    for folded in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut responses = script(3);
        responses.push(text_response("summary"));
        responses.push(text_response("done"));
        // Queued while the summary is written, so the Agent goes on after it.
        let (steer_tx, mut steer_rx) = mpsc::channel(4);
        let (mut agent, requests) = agent_for_with_steering(
            responses,
            failing(&calls),
            Some(Default::default()),
            Some((steer_tx, 4)),
        );
        agent.config.resolved.max_tool_iterations = 3;
        if folded {
            let mut hooks = crate::hooks::HookRunner::new();
            hooks.register(Box::new(FoldSummary));
            agent.hook_runner = Some(Arc::new(hooks));
        }
        let (tx, _rx) = mpsc::channel(256);
        agent
            .turn_streamed_with_steering_state("fetch it", tx, None, Some(&mut steer_rx))
            .await
            .expect("steered turn completes");
        assert_eq!(
            requests.lock().len(),
            5,
            "the turn went on after its summary"
        );
        assert_eq!(
            requests_with_a_note(&requests),
            [if folded { 4 } else { 3 }]
        );
    }
}

#[tokio::test]
async fn a_delayed_warning_is_dropped_once_it_no_longer_applies() {
    /// Rewrites the request that would have carried the note, so the note waits.
    struct RewriteFourth(AtomicUsize);
    #[async_trait]
    impl crate::hooks::HookHandler for RewriteFourth {
        fn name(&self) -> &str {
            "rewrite-fourth"
        }
        async fn before_llm_call(
            &self,
            messages: &mut Vec<ChatMessage>,
            _model: &mut String,
        ) -> crate::hooks::HookResult<()> {
            if self.0.fetch_add(1, Ordering::SeqCst) == 3 {
                let user = messages.iter_mut().find(|m| m.role == "user");
                user.expect("a user message").content.push('!');
            }
            crate::hooks::HookResult::Continue(())
        }
    }

    for changed in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut responses = script(3);
        if changed {
            let mut call = tool_call("other", "fetch");
            call.arguments = r#"{"value":"other"}"#.into();
            responses.push(tool_response(vec![call]));
        }
        responses.push(text_response("done"));
        let (mut agent, requests) =
            agent_for_with_steering(responses, failing(&calls), Some(Default::default()), None);
        let mut hooks = crate::hooks::HookRunner::new();
        hooks.register(Box::new(RewriteFourth(AtomicUsize::new(0))));
        agent.hook_runner = Some(Arc::new(hooks));
        let (tx, _rx) = mpsc::channel(256);
        agent
            .turn_streamed_with_steering_state("fetch it", tx, None, None)
            .await
            .expect("the turn completes");
        assert_eq!(requests.lock().len(), if changed { 5 } else { 4 });
        assert!(requests_with_a_note(&requests).is_empty(), "{changed}");
    }
}

#[tokio::test]
async fn activated_aliases_share_recovery_admission_and_canonical_ignore() {
    for return_error in [false, true] {
        for ignored in [false, true] {
            let calls = Arc::new(AtomicUsize::new(0));
            let responses = vec![
                tool_response(vec![tool_call("alias-0", "fetch")]),
                tool_response(vec![tool_call("alias-1", "server__fetch")]),
                tool_response(vec![tool_call("alias-2", "fetch")]),
                tool_response(vec![
                    tool_call("alias-3", "server__fetch"),
                    tool_call("alias-4", "fetch"),
                    tool_call("alias-5", "server__fetch"),
                ]),
                text_response("done"),
            ];
            let pacing = zeroclaw_config::schema::PacingConfig {
                loop_ignore_tools: if ignored {
                    vec!["server__fetch".into()]
                } else {
                    Vec::new()
                },
                ..Default::default()
            };
            let (mut agent, requests) = agent_for(responses, failing(&calls), Some(pacing));
            agent.tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
            let mut tool = failing(&calls);
            tool.name = "server__fetch";
            tool.return_error = return_error;
            let mut activated = crate::tools::ActivatedToolSet::new();
            activated.activate("server__fetch".into(), Arc::new(tool));
            agent.activated_tools = Some(Arc::new(std::sync::Mutex::new(activated)));
            agent.config.resolved.parallel_tools = true;

            let (response, events) = run(&mut agent, true).await;
            assert_eq!(calls.load(Ordering::SeqCst), if ignored { 6 } else { 4 });
            assert_eq!(requests.lock().len(), if ignored { 5 } else { 4 });
            assert_eq!(
                result_ids(&agent.agent),
                [
                    "alias-0", "alias-1", "alias-2", "alias-3", "alias-4", "alias-5"
                ]
            );
            let requested_names: Vec<_> = agent
                .history
                .iter()
                .flat_map(|message| match message {
                    ConversationMessage::AssistantToolCalls { tool_calls, .. } => {
                        tool_calls.iter().map(|call| call.name.as_str()).collect()
                    }
                    _ => Vec::new(),
                })
                .collect();
            assert_eq!(
                requested_names,
                [
                    "fetch",
                    "server__fetch",
                    "fetch",
                    "server__fetch",
                    "fetch",
                    "server__fetch"
                ]
            );
            if ignored {
                assert_eq!(
                    response, "done",
                    "canonical ignore covers short aliases too"
                );
            } else {
                assert!(response.contains(&crate::i18n::get_required_cli_string(
                    "turn-repeated-failure-exhausted"
                )));
                let skipped =
                    crate::i18n::get_required_cli_string("turn-repeated-failure-retry-skipped");
                assert_eq!(
                    events.iter().filter(|event| {
                        matches!(event, TurnEvent::ToolResult { output, .. } if output == &skipped)
                    }).count(),
                    2
                );
            }
        }
    }
}

/// Drive the plain tool loop, which uses the pattern detector.
async fn run_plain_loop(
    tool_name: &'static str,
    responses: Vec<ChatResponse>,
    rounds: usize,
) -> (Vec<Vec<ChatMessage>>, Vec<ChatMessage>, Result<String>) {
    let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let provider = RecordingProvider {
        scripted: ScriptedProvider::new(responses),
        requests: Arc::clone(&requests),
        steering: None,
    };
    let mut tool = failing(&Arc::default());
    tool.name = tool_name;
    tool.success = true;
    let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(tool)]);
    let mut history = vec![ChatMessage::system("prompt"), ChatMessage::user("fetch it")];
    let result = crate::agent::loop_::agent_turn(
        None,
        &provider,
        &mut history,
        &mut false,
        &mut None,
        &tools,
        &crate::observability::NoopObserver,
        "test",
        "test-model",
        None,
        true,
        "cli",
        None,
        &zeroclaw_config::schema::MultimodalConfig::default(),
        rounds,
        None,
        None,
        &[],
        &[tool_name.to_string()],
        None,
        None,
        false,
        false,
        0,
        2,
        0,
        None,
        zeroclaw_api::ingress::TurnOrigin::SubTurn,
        None,
        None,
        None,
    )
    .await;
    let requests = requests.lock().clone();
    (requests, history, result)
}

fn polls(tool_name: &str, rounds: usize) -> Vec<ChatResponse> {
    (0..rounds)
        .map(|n| {
            let args = serde_json::json!({ "page": n });
            tool_response(vec![tool_call_args(&format!("poll-{n}"), tool_name, args)])
        })
        .collect()
}

#[tokio::test]
async fn detector_notes_only_touch_the_end_of_native_and_text_requests() {
    // Different calls, same output: the detector speaks from the fifth call on
    // and never stops the turn, so the round limit ends it with a note pending.
    const ROUNDS: usize = 8;
    let native = polls("poll", ROUNDS);
    let text: Vec<_> = (0..ROUNDS)
        .map(|n| {
            let call = serde_json::json!({ "name": "poll", "arguments": { "page": n } });
            text_response(&format!("<tool_call>{call}</tool_call>"))
        })
        .collect();
    for (responses, result_role) in [(native, "tool"), (text, "user")] {
        let (requests, history, result) = run_plain_loop("poll", responses, ROUNDS).await;
        result.expect("plain loop completes");
        assert_eq!(requests.len(), ROUNDS + 1);
        assert!(requests[1].last().unwrap().role == result_role);
        let notes = assert_only_appended(&requests);
        assert_eq!(notes.iter().take_while(|note| note.is_none()).count(), 5);
        assert!(notes[5..].iter().all(Option::is_some), "{notes:?}");
        assert!(
            requests[ROUNDS]
                .last()
                .unwrap()
                .content
                .contains("exceeded maximum tool iterations"),
            "the final summary request carries the pending note"
        );
        assert!(
            !format!("{history:?}").contains(NOTE),
            "notes are not saved"
        );
    }
}

#[tokio::test]
async fn a_tool_name_in_a_note_is_not_an_attachment_in_any_request() {
    const ROUNDS: usize = 6;
    const NAME: &str = "poll[IMAGE:data:image/png;base64,iVBORw0KGgo=]";
    let (requests, _, result) = run_plain_loop(NAME, polls(NAME, ROUNDS), ROUNDS).await;
    result.expect("plain loop completes");
    let noted: Vec<_> = requests
        .iter()
        .filter_map(|request| request.last().filter(|last| last.content.contains(NOTE)))
        .collect();
    assert_eq!(
        noted.iter().map(|last| &*last.role).collect::<Vec<_>>(),
        ["tool", "user"],
        "an ordinary request and the final summary"
    );
    for last in noted {
        assert!(last.content.contains("pollIMAGE:data:"), "{}", last.content);
        let (_, images) = zeroclaw_providers::multimodal::parse_image_markers(&last.content);
        assert_eq!(images, Vec::<String>::new());
    }
}
