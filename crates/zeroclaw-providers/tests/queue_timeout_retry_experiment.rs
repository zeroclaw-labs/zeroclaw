use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::OwnedReadHalf;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinHandle;
use zeroclaw_api::model_provider::{ChatMessage, ChatRequest, ModelProvider};
use zeroclaw_providers::ProviderDispatch;
use zeroclaw_providers::ReliableProviderTerminalFailure;
use zeroclaw_providers::compatible::{AuthStyle, OpenAiCompatibleModelProvider};
use zeroclaw_providers::dispatch::{AccountedChatScope, AttemptUsageOutcome};
use zeroclaw_providers::reliable::ReliableModelProvider;

const CLIENT_TIMEOUT_SECS: u64 = 2;
const BACKOFF_MS: u64 = 50;
const RUNS: usize = 5;
const QUIESCE_LIMIT: Duration = Duration::from_secs(10);
const START_GATE_LIMIT: Duration = Duration::from_secs(5);
const CLEANUP_LIMIT: Duration = Duration::from_secs(2);
const LOGICAL_IDS: [&str; 2] = ["A", "B"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Policy {
    Abort,
    Continue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fate {
    Completed,
    CompletedAfterDisconnect,
    CancelledInQueue,
    CancelledExecuting,
    Rejected,
}

#[derive(Debug, Clone)]
struct AttemptRecord {
    id: usize,
    logical: String,
    arrival: Duration,
    exec_start: Option<Duration>,
    disconnect: Option<Duration>,
    exec_cancel: Option<Duration>,
    exec_complete: Option<Duration>,
    response_written: Option<Duration>,
    response_error: Option<String>,
    fate: Option<Fate>,
}

impl AttemptRecord {
    fn queue_wait(&self) -> Option<Duration> {
        let left_queue = self.exec_start.or(self.exec_cancel)?;
        Some(left_queue.saturating_sub(self.arrival))
    }

    fn exec_end(&self) -> Option<Duration> {
        self.exec_complete.or(self.exec_cancel)
    }

    fn executed(&self) -> Duration {
        match (self.exec_start, self.exec_end()) {
            (Some(start), Some(end)) => end.saturating_sub(start),
            _ => Duration::ZERO,
        }
    }

    fn post_disconnect(&self) -> Duration {
        match (self.disconnect, self.exec_start, self.exec_end()) {
            (Some(gone), Some(start), Some(end)) => end.saturating_sub(gone.max(start)),
            _ => Duration::ZERO,
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct ExecBreakdown {
    total: Duration,
    useful: Duration,
    abandoned: Duration,
    undelivered_finished: Duration,
    post_disconnect: Duration,
    wasted: Duration,
}

impl ExecBreakdown {
    fn of<'a>(
        attempts: impl IntoIterator<Item = &'a AttemptRecord>,
        delivered: &HashSet<usize>,
    ) -> Self {
        let mut breakdown = Self::default();
        for attempt in attempts {
            let executed = attempt.executed();
            breakdown.total += executed;
            breakdown.post_disconnect += attempt.post_disconnect();
            if delivered.contains(&attempt.id) {
                breakdown.useful += executed;
            } else if attempt.exec_complete.is_some() {
                breakdown.undelivered_finished += executed;
            } else {
                breakdown.abandoned += executed;
            }
        }
        breakdown.wasted = breakdown.abandoned + breakdown.undelivered_finished;
        breakdown
    }

    fn render(&self) -> String {
        format!(
            "total_exec_ms={} useful_exec_ms={} abandoned_exec_ms={} undelivered_finished_exec_ms={} \
             post_disconnect_exec_ms={} wasted_exec_ms={}",
            ms(self.total),
            ms(self.useful),
            ms(self.abandoned),
            ms(self.undelivered_finished),
            ms(self.post_disconnect),
            ms(self.wasted),
        )
    }
}

fn service_time(logical: &str) -> Duration {
    match logical {
        "A" => Duration::from_millis(1500),
        "B" => Duration::from_millis(1000),
        _ => Duration::from_millis(100),
    }
}

struct Gauge<'a> {
    counter: &'a AtomicUsize,
    idle: Option<&'a Notify>,
}

impl<'a> Gauge<'a> {
    fn enter(counter: &'a AtomicUsize, peak: &AtomicUsize, idle: Option<&'a Notify>) -> Self {
        let now = counter.fetch_add(1, Ordering::SeqCst) + 1;
        peak.fetch_max(now, Ordering::SeqCst);
        Self { counter, idle }
    }
}

impl Drop for Gauge<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
        if let Some(idle) = self.idle {
            idle.notify_waiters();
        }
    }
}

struct ServerState {
    epoch: Instant,
    policy: Policy,
    slot: Arc<Semaphore>,
    next_id: AtomicUsize,
    unparsed: AtomicUsize,
    active: AtomicUsize,
    peak_active: AtomicUsize,
    queued: AtomicUsize,
    peak_queued: AtomicUsize,
    executing: AtomicUsize,
    peak_executing: AtomicUsize,
    records: Mutex<Vec<AttemptRecord>>,
    started: Mutex<HashSet<String>>,
    started_notify: Notify,
    idle_notify: Notify,
}

impl ServerState {
    fn now(&self) -> Duration {
        self.epoch.elapsed()
    }

    fn update(&self, id: usize, apply: impl FnOnce(&mut AttemptRecord)) {
        let mut records = self.records.lock().expect("records lock");
        if let Some(record) = records.iter_mut().find(|record| record.id == id) {
            apply(record);
        }
    }

    fn mark_started(&self, logical: &str) {
        self.started
            .lock()
            .expect("started lock")
            .insert(logical.to_string());
        self.started_notify.notify_waiters();
    }

    async fn wait_started(&self, logical: &str) {
        loop {
            let notified = self.started_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.started.lock().expect("started lock").contains(logical) {
                return;
            }
            notified.await;
        }
    }

    async fn wait_idle(&self, limit: Duration) -> bool {
        tokio::time::timeout(limit, async {
            loop {
                let notified = self.idle_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.active.load(Ordering::SeqCst) == 0 {
                    return;
                }
                notified.await;
            }
        })
        .await
        .is_ok()
    }
}

struct MockServer {
    base_url: String,
    state: Arc<ServerState>,
    accept_task: JoinHandle<()>,
    connection_tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl MockServer {
    async fn start(policy: Policy, epoch: Instant) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback mock server");
        let addr = listener.local_addr().expect("mock server address");
        let state = Arc::new(ServerState {
            epoch,
            policy,
            slot: Arc::new(Semaphore::new(1)),
            next_id: AtomicUsize::new(0),
            unparsed: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            peak_active: AtomicUsize::new(0),
            queued: AtomicUsize::new(0),
            peak_queued: AtomicUsize::new(0),
            executing: AtomicUsize::new(0),
            peak_executing: AtomicUsize::new(0),
            records: Mutex::new(Vec::new()),
            started: Mutex::new(HashSet::new()),
            started_notify: Notify::new(),
            idle_notify: Notify::new(),
        });
        let connection_tasks = Arc::new(Mutex::new(Vec::new()));
        let accept_state = Arc::clone(&state);
        let accept_connections = Arc::clone(&connection_tasks);
        let accept_task = ::zeroclaw_spawn::spawn!(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let state = Arc::clone(&accept_state);
                let handle = ::zeroclaw_spawn::spawn!(handle_connection(state, socket));
                accept_connections
                    .lock()
                    .expect("connection list lock")
                    .push(handle);
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            state,
            accept_task,
            connection_tasks,
        }
    }

    async fn shutdown(self) -> (bool, bool) {
        let quiescent = self.state.wait_idle(QUIESCE_LIMIT).await;
        let cleanup = tokio::time::timeout(CLEANUP_LIMIT, async move {
            self.accept_task.abort();
            let mut clean = !matches!(self.accept_task.await, Err(error) if error.is_panic());
            let connections: Vec<_> = self
                .connection_tasks
                .lock()
                .expect("connection list lock")
                .drain(..)
                .collect();
            for task in connections {
                task.abort();
                clean &= !matches!(task.await, Err(error) if error.is_panic());
            }
            clean
        })
        .await;
        (quiescent, cleanup.unwrap_or(false))
    }
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn read_request(reader: &mut OwnedReadHalf) -> Option<(String, Vec<u8>)> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        if let Some(position) = find_subsequence(&buffer, b"\r\n\r\n") {
            break position + 4;
        }
        let read = reader.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let request_line = head.lines().next().unwrap_or_default().to_string();
    let length = head
        .to_ascii_lowercase()
        .lines()
        .find_map(|line| line.strip_prefix("content-length:").map(str::to_string))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while buffer.len() < header_end + length {
        let read = reader.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    Some((
        request_line,
        buffer[header_end..header_end + length].to_vec(),
    ))
}

// A raw socket lets the server observe the client's FIN while a reply is held.
async fn wait_disconnect(reader: &mut OwnedReadHalf) {
    let mut scratch = [0_u8; 256];
    loop {
        match reader.read(&mut scratch).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
}

fn logical_id(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    text.split("logical=")
        .nth(1)
        .map(|rest| {
            rest.chars()
                .take_while(char::is_ascii_alphanumeric)
                .collect::<String>()
        })
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| "?".to_string())
}

async fn handle_connection(state: Arc<ServerState>, socket: TcpStream) {
    let _active = Gauge::enter(&state.active, &state.peak_active, Some(&state.idle_notify));
    let (mut reader, mut writer) = socket.into_split();
    let Some((request_line, body)) = read_request(&mut reader).await else {
        state.unparsed.fetch_add(1, Ordering::SeqCst);
        return;
    };
    let arrival = state.now();
    let id = state.next_id.fetch_add(1, Ordering::SeqCst) + 1;
    let logical = logical_id(&body);
    state
        .records
        .lock()
        .expect("records lock")
        .push(AttemptRecord {
            id,
            logical: logical.clone(),
            arrival,
            exec_start: None,
            disconnect: None,
            exec_cancel: None,
            exec_complete: None,
            response_written: None,
            response_error: None,
            fate: None,
        });

    if !request_line.starts_with("POST /chat/completions ") {
        state.update(id, |record| record.fate = Some(Fate::Rejected));
        let _ = writer
            .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .await;
        return;
    }

    let mut disconnected = false;
    let queued = Gauge::enter(&state.queued, &state.peak_queued, None);
    let early_permit = tokio::select! {
        permit = Arc::clone(&state.slot).acquire_owned() => Some(permit.expect("slot stays open")),
        () = wait_disconnect(&mut reader) => None,
    };
    let permit = match early_permit {
        Some(permit) => permit,
        None => {
            disconnected = true;
            let at = state.now();
            state.update(id, |record| record.disconnect = Some(at));
            if state.policy == Policy::Abort {
                drop(queued);
                state.update(id, |record| {
                    record.exec_cancel = Some(at);
                    record.fate = Some(Fate::CancelledInQueue);
                });
                return;
            }
            Arc::clone(&state.slot)
                .acquire_owned()
                .await
                .expect("slot stays open")
        }
    };
    drop(queued);

    let executing = Gauge::enter(&state.executing, &state.peak_executing, None);
    let exec_start = state.now();
    state.update(id, |record| record.exec_start = Some(exec_start));
    state.mark_started(&logical);

    let work = tokio::time::sleep(service_time(&logical));
    tokio::pin!(work);
    if !disconnected {
        tokio::select! {
            () = &mut work => {}
            () = wait_disconnect(&mut reader) => {
                disconnected = true;
                let at = state.now();
                state.update(id, |record| record.disconnect = Some(at));
                if state.policy == Policy::Abort {
                    drop(executing);
                    drop(permit);
                    state.update(id, |record| {
                        record.exec_cancel = Some(at);
                        record.fate = Some(Fate::CancelledExecuting);
                    });
                    return;
                }
            }
        }
    }
    work.await;
    let done = state.now();
    drop(executing);
    drop(permit);
    state.update(id, |record| {
        record.exec_complete = Some(done);
        record.fate = Some(if disconnected {
            Fate::CompletedAfterDisconnect
        } else {
            Fate::Completed
        });
    });

    let body = format!(
        r#"{{"choices":[{{"message":{{"role":"assistant","content":"synthetic reply {logical} attempt {id}"}},"finish_reason":"stop"}}],"usage":{{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}}}"#
    );
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let written = async {
        writer.write_all(response.as_bytes()).await?;
        writer.flush().await?;
        writer.shutdown().await
    }
    .await;
    match written {
        Ok(()) => {
            let at = state.now();
            state.update(id, |record| record.response_written = Some(at));
        }
        Err(error) => {
            state.update(id, |record| {
                record.response_error = Some(error.kind().to_string())
            });
        }
    }
}

#[derive(Debug, Clone)]
struct LogicalRecord {
    logical: String,
    start: Duration,
    end: Duration,
    ok: bool,
    client_attempts: usize,
    client_outcomes: Vec<String>,
    terminal_kind: Option<String>,
    reqwest_timeout_in_chain: bool,
    error_head: Option<String>,
}

fn provider(base_url: &str, retries: u32) -> ReliableModelProvider {
    let compatible = OpenAiCompatibleModelProvider::builder("queue_probe")
        .display_name("Queue Probe")
        .base_url(base_url)
        .credential(None)
        .auth_style(AuthStyle::Bearer)
        .timeout_secs(CLIENT_TIMEOUT_SECS)
        .build();
    ReliableModelProvider::new(
        "queue_probe",
        vec![(
            "primary".to_string(),
            Box::new(compatible) as Box<dyn ModelProvider>,
        )],
        retries,
        BACKOFF_MS,
    )
}

fn outcome_label(outcome: &AttemptUsageOutcome) -> String {
    match outcome {
        AttemptUsageOutcome::Complete(_) => "complete".to_string(),
        AttemptUsageOutcome::Missing => "missing".to_string(),
        AttemptUsageOutcome::Invalid { reason, .. } => format!("invalid({reason:?})"),
        AttemptUsageOutcome::OutcomeUnknown { observed } => {
            format!("unknown(observed={})", observed.is_some())
        }
    }
}

async fn run_logical(
    provider: &ReliableModelProvider,
    logical: &str,
    epoch: Instant,
) -> LogicalRecord {
    let messages = [ChatMessage::user(format!(
        "synthetic probe logical={logical}"
    ))];
    let start = epoch.elapsed();
    let scope = AccountedChatScope::new();
    let result = scope
        .scope(ProviderDispatch::from_ref(provider).chat(
            ChatRequest {
                messages: &messages,
                tools: None,
                thinking: None,
            },
            "synthetic-model",
            Some(0.0),
        ))
        .await;
    if result.is_ok() {
        scope.mark_logical_success();
    }
    let report = scope.take();
    let end = epoch.elapsed();

    let (terminal_kind, reqwest_timeout_in_chain, error_head) = match &result {
        Ok(_) => (None, false, None),
        Err(error) => (
            error
                .chain()
                .find_map(|cause| cause.downcast_ref::<ReliableProviderTerminalFailure>())
                .map(|failure| format!("{:?}", failure.kind())),
            error.chain().any(|cause| {
                cause
                    .downcast_ref::<reqwest::Error>()
                    .is_some_and(reqwest::Error::is_timeout)
            }),
            error
                .to_string()
                .lines()
                .next()
                .map(|line| line.chars().take(180).collect()),
        ),
    };

    LogicalRecord {
        logical: logical.to_string(),
        start,
        end,
        ok: result.is_ok(),
        client_attempts: report.attempts().len(),
        client_outcomes: report
            .attempts()
            .iter()
            .map(|attempt| outcome_label(attempt.outcome()))
            .collect(),
        terminal_kind,
        reqwest_timeout_in_chain,
        error_head,
    }
}

struct RunOutcome {
    logical: Vec<LogicalRecord>,
    attempts: Vec<AttemptRecord>,
    peak_active: usize,
    peak_queued: usize,
    peak_executing: usize,
    gate_timed_out: bool,
    idle_before_b: bool,
    quiescent: bool,
    cleanup_ok: bool,
    unparsed_connections: usize,
    end_active: usize,
    end_queued: usize,
    end_executing: usize,
    end_free_slots: usize,
}

impl RunOutcome {
    fn attempts_of<'a>(&'a self, logical: &'a str) -> impl Iterator<Item = &'a AttemptRecord> {
        self.attempts
            .iter()
            .filter(move |attempt| attempt.logical == logical)
    }

    fn delivered(&self) -> HashSet<usize> {
        self.logical
            .iter()
            .filter(|record| record.ok)
            .filter_map(|record| self.attempts_of(&record.logical).last())
            .filter(|attempt| attempt.fate == Some(Fate::Completed))
            .map(|attempt| attempt.id)
            .collect()
    }

    fn breakdown(&self) -> ExecBreakdown {
        ExecBreakdown::of(&self.attempts, &self.delivered())
    }
}

async fn run_experiment(policy: Policy, retries: u32, concurrent: bool) -> RunOutcome {
    let epoch = Instant::now();
    let server = MockServer::start(policy, epoch).await;
    let provider = provider(&server.base_url, retries);
    let state = Arc::clone(&server.state);
    let mut gate_timed_out = false;
    let mut idle_before_b = true;

    let logical = if concurrent {
        let (a, (b, gate)) = tokio::join!(run_logical(&provider, "A", epoch), async {
            let gate = tokio::time::timeout(START_GATE_LIMIT, state.wait_started("A"))
                .await
                .is_err();
            (run_logical(&provider, "B", epoch).await, gate)
        });
        gate_timed_out = gate;
        vec![a, b]
    } else {
        let a = run_logical(&provider, "A", epoch).await;
        idle_before_b = state.wait_idle(QUIESCE_LIMIT).await;
        let b = run_logical(&provider, "B", epoch).await;
        vec![a, b]
    };

    let (quiescent, cleanup_ok) = server.shutdown().await;
    let mut attempts = state.records.lock().expect("records lock").clone();
    attempts.sort_by_key(|record| record.id);
    RunOutcome {
        logical,
        attempts,
        peak_active: state.peak_active.load(Ordering::SeqCst),
        peak_queued: state.peak_queued.load(Ordering::SeqCst),
        peak_executing: state.peak_executing.load(Ordering::SeqCst),
        gate_timed_out,
        idle_before_b,
        quiescent,
        cleanup_ok,
        unparsed_connections: state.unparsed.load(Ordering::SeqCst),
        end_active: state.active.load(Ordering::SeqCst),
        end_queued: state.queued.load(Ordering::SeqCst),
        end_executing: state.executing.load(Ordering::SeqCst),
        end_free_slots: state.slot.available_permits(),
    }
}

fn validity_problems(outcome: &RunOutcome, concurrent: bool) -> Vec<String> {
    let mut problems = Vec::new();
    if concurrent {
        if outcome.gate_timed_out {
            problems.push("start gate timed out".to_string());
        }
        let a_started = outcome.attempts_of("A").next().and_then(|a| a.exec_start);
        let b_arrived = outcome.attempts_of("B").next().map(|b| b.arrival);
        if !matches!((a_started, b_arrived), (Some(a), Some(b)) if b >= a) {
            problems.push("B did not arrive after A started executing".to_string());
        }
    }
    if !outcome.idle_before_b {
        problems.push("server was not idle before the sequential B request".to_string());
    }
    if !outcome.quiescent {
        problems.push("server did not drain".to_string());
    }
    if !outcome.cleanup_ok {
        problems.push("server tasks did not shut down cleanly".to_string());
    }
    if outcome.unparsed_connections > 0 {
        problems.push(format!(
            "{} connection(s) closed before sending a full request",
            outcome.unparsed_connections
        ));
    }
    let leftover = (
        outcome.end_active,
        outcome.end_queued,
        outcome.end_executing,
        outcome.end_free_slots,
    );
    if leftover != (0, 0, 0, 1) {
        problems.push(format!(
            "outstanding work at end: active={} queued={} executing={} free_slots={}",
            leftover.0, leftover.1, leftover.2, leftover.3
        ));
    }
    for (index, attempt) in outcome.attempts.iter().enumerate() {
        if attempt.id != index + 1 {
            problems.push(format!("attempt ids are not contiguous at #{}", attempt.id));
        }
        if !LOGICAL_IDS.contains(&attempt.logical.as_str()) {
            problems.push(format!(
                "attempt #{} has unknown logical id {}",
                attempt.id, attempt.logical
            ));
        }
        match attempt.fate {
            None => problems.push(format!("attempt #{} has no recorded fate", attempt.id)),
            Some(Fate::Rejected) => problems.push(format!(
                "attempt #{} was not a chat completion request",
                attempt.id
            )),
            Some(_) => {}
        }
    }
    let delivered = outcome.delivered();
    let required: &[&str] = if concurrent { &["A"] } else { &LOGICAL_IDS };
    for record in &outcome.logical {
        let Some(last) = outcome.attempts_of(&record.logical).last() else {
            problems.push(format!("logical {} has no server attempt", record.logical));
            continue;
        };
        if record.ok && !delivered.contains(&last.id) {
            problems.push(format!(
                "logical {} succeeded but its last attempt #{} did not complete",
                record.logical, last.id
            ));
        }
        if required.contains(&record.logical.as_str()) && !record.ok {
            problems.push(format!("baseline request {} failed", record.logical));
        }
    }
    problems
}

fn ms(value: Duration) -> u128 {
    value.as_millis()
}

fn opt_ms(value: Option<Duration>) -> String {
    value.map_or_else(|| "-".to_string(), |value| ms(value).to_string())
}

fn span<T: Ord + Copy + std::fmt::Display>(values: &[T]) -> String {
    match (values.iter().min(), values.iter().max()) {
        (Some(min), Some(max)) => format!("{min}..{max}"),
        _ => "-".to_string(),
    }
}

fn render_run(label: &str, run: &str, outcome: &RunOutcome) -> String {
    let delivered = outcome.delivered();
    let mut out = String::new();
    let _ = writeln!(
        out,
        "[{label} {run}] server_attempts={} peak_active={} peak_queued={} peak_executing={} {} \
         gate_timed_out={} idle_before_b={} quiescent={} cleanup_ok={} unparsed_connections={} \
         end_active={} end_queued={} end_executing={} end_free_slots={}",
        outcome.attempts.len(),
        outcome.peak_active,
        outcome.peak_queued,
        outcome.peak_executing,
        outcome.breakdown().render(),
        outcome.gate_timed_out,
        outcome.idle_before_b,
        outcome.quiescent,
        outcome.cleanup_ok,
        outcome.unparsed_connections,
        outcome.end_active,
        outcome.end_queued,
        outcome.end_executing,
        outcome.end_free_slots,
    );
    for record in &outcome.logical {
        let server_attempts = outcome.attempts_of(&record.logical).count();
        let _ = writeln!(
            out,
            "  logical {} ok={} start={} end={} latency_ms={} client_attempts={} server_attempts={} \
             attempt_counts_match={} {} client_outcomes={:?} terminal_kind={} reqwest_timeout_in_chain={} error={}",
            record.logical,
            record.ok,
            ms(record.start),
            ms(record.end),
            ms(record.end.saturating_sub(record.start)),
            record.client_attempts,
            server_attempts,
            record.client_attempts == server_attempts,
            ExecBreakdown::of(outcome.attempts_of(&record.logical), &delivered).render(),
            record.client_outcomes,
            record.terminal_kind.as_deref().unwrap_or("-"),
            record.reqwest_timeout_in_chain,
            record.error_head.as_deref().unwrap_or("-"),
        );
    }
    for record in &outcome.attempts {
        let _ = writeln!(
            out,
            "    attempt #{} logical={} arrival={} exec_start={} queue_wait_ms={} disconnect={} \
             exec_cancel={} exec_complete={} exec_ms={} post_disconnect_ms={} delivered={} \
             response_written={} response_error={} fate={:?}",
            record.id,
            record.logical,
            ms(record.arrival),
            opt_ms(record.exec_start),
            opt_ms(record.queue_wait()),
            opt_ms(record.disconnect),
            opt_ms(record.exec_cancel),
            opt_ms(record.exec_complete),
            ms(record.executed()),
            ms(record.post_disconnect()),
            delivered.contains(&record.id),
            opt_ms(record.response_written),
            record.response_error.as_deref().unwrap_or("-"),
            record.fate,
        );
    }
    out
}

fn render_summary(label: &str, runs: &[RunOutcome]) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "[{label} summary] measured_runs={} (warm-up run excluded)",
        runs.len()
    );
    for logical in LOGICAL_IDS {
        let mut ok = 0;
        let mut latencies = Vec::new();
        let mut attempts = Vec::new();
        let mut mismatches = 0;
        for run in runs {
            for record in run
                .logical
                .iter()
                .filter(|record| record.logical == logical)
            {
                ok += usize::from(record.ok);
                latencies.push(ms(record.end.saturating_sub(record.start)));
                attempts.push(record.client_attempts);
                mismatches +=
                    usize::from(run.attempts_of(logical).count() != record.client_attempts);
            }
        }
        let _ = writeln!(
            out,
            "  logical {logical} ok={ok}/{} latency_ms={} client_attempts={} attempt_count_mismatches={mismatches}",
            latencies.len(),
            span(&latencies),
            span(&attempts),
        );
    }
    let breakdowns: Vec<ExecBreakdown> = runs.iter().map(RunOutcome::breakdown).collect();
    let field = |pick: fn(&ExecBreakdown) -> Duration| {
        span(&breakdowns.iter().map(|b| ms(pick(b))).collect::<Vec<_>>())
    };
    let _ = writeln!(
        out,
        "  total_exec_ms={} useful_exec_ms={} abandoned_exec_ms={} undelivered_finished_exec_ms={} \
         post_disconnect_exec_ms={} wasted_exec_ms={}",
        field(|b| b.total),
        field(|b| b.useful),
        field(|b| b.abandoned),
        field(|b| b.undelivered_finished),
        field(|b| b.post_disconnect),
        field(|b| b.wasted),
    );
    out
}

fn report(label: &str, run: &str, outcome: &RunOutcome, concurrent: bool) {
    println!("{}", render_run(label, run, outcome));
    let problems = validity_problems(outcome, concurrent);
    assert!(
        problems.is_empty(),
        "[{label} {run}] invalid run: {problems:?}"
    );
}

async fn run_series(label: &str, policy: Policy, retries: u32, concurrent: bool) {
    println!(
        "[{label} warm-up] excluded from the measured summary because it absorbs one-time process and HTTP client set-up"
    );
    let warm_up = run_experiment(policy, retries, concurrent).await;
    report(label, "warm-up", &warm_up, concurrent);
    let mut measured = Vec::with_capacity(RUNS);
    for run in 1..=RUNS {
        let outcome = run_experiment(policy, retries, concurrent).await;
        report(label, &format!("run {run}"), &outcome, concurrent);
        measured.push(outcome);
    }
    println!("{}", render_summary(label, &measured));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "research experiment on the real clock; run explicitly with --ignored"]
async fn e1_baseline_individual_requests() {
    run_series("E1", Policy::Abort, 0, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "research experiment on the real clock; run explicitly with --ignored"]
async fn e2_contention_without_retries() {
    run_series("E2", Policy::Abort, 0, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "research experiment on the real clock; run explicitly with --ignored"]
async fn e3_contention_with_retries_abort() {
    run_series("E3", Policy::Abort, 2, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "research experiment on the real clock; run explicitly with --ignored"]
async fn e4_contention_with_retries_continue() {
    run_series("E4", Policy::Continue, 2, true).await;
}
