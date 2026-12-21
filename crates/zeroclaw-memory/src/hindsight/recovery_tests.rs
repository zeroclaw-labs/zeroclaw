//! Fault injection at the durable worker/HTTP boundary, with process-local
//! handles dropped between attempts to exercise restart reconciliation.
use super::*;
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Default)]
pub(crate) struct ServerState {
    drop_ack: bool,
    missing_as_404: bool,
    pub(crate) retain_posts: usize,
    pub(crate) retained: Vec<serde_json::Value>,
    retry_posts: usize,
    consolidation_posts: usize,
    recall_posts: usize,
    pub(crate) deletes: usize,
    operation: Option<String>,
    pub(crate) status: String,
    has_model: bool,
    pub(crate) model_reads: Vec<String>,
    pub(crate) page: Option<String>,
    refresh_posts: usize,
    refresh_status: String,
}
pub(crate) struct FaultApi {
    pub(crate) url: String,
    pub(crate) state: Arc<Mutex<ServerState>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl FaultApi {
    pub(crate) fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let state = Arc::new(Mutex::new(ServerState::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let shared = state.clone();
        let stopping = stop.clone();
        let thread = std::thread::spawn(move || {
            while !stopping.load(Ordering::Relaxed) {
                let (mut stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => panic!("fixture accept: {error}"),
                };
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(3)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 4096];
                let split = loop {
                    let n = stream.read(&mut buffer).unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&buffer[..n]);
                    assert!(bytes.len() < 1024 * 1024);
                    if let Some(index) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        break index + 4;
                    }
                };
                let header = String::from_utf8(bytes[..split].to_vec()).unwrap();
                let length = header
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                while bytes.len() < split + length {
                    let n = stream.read(&mut buffer).unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&buffer[..n]);
                }
                let mut parts = header.lines().next().unwrap().split_whitespace();
                let method = parts.next().unwrap();
                let path = parts.next().unwrap().split('?').next().unwrap();
                let body: serde_json::Value = if length == 0 {
                    serde_json::Value::Null
                } else {
                    serde_json::from_slice(&bytes[split..split + length]).unwrap()
                };
                let mut s = shared.lock().unwrap();
                let (code, response) = if method == "POST" && path.ends_with("/memories") {
                    s.retain_posts += 1;
                    s.retained.push(body.clone());
                    s.operation = Some(body["operation_id"].as_str().unwrap().into());
                    if s.status.is_empty() {
                        s.status = "processing".into();
                    }
                    if s.drop_ack {
                        s.drop_ack = false;
                        continue;
                    }
                    (
                        200,
                        serde_json::json!({"operation_id":s.operation,"status":"accepted"}),
                    )
                } else if method == "POST" && path.ends_with("/consolidate") {
                    s.consolidation_posts += 1;
                    (
                        200,
                        serde_json::json!({"operation_id":"test-consolidation"}),
                    )
                } else if path.ends_with("/recall") {
                    s.recall_posts += 1;
                    (
                        200,
                        serde_json::json!({"results":[{"id":"fixture-fact","text":"The fictional Larch project uses SQLite."}]}),
                    )
                } else if path.ends_with("/retry") {
                    s.retry_posts += 1;
                    s.status = "processing".into();
                    (200, serde_json::json!({}))
                } else if path.ends_with("/operations/refresh-fixture") {
                    (200, serde_json::json!({"status":s.refresh_status}))
                } else if path.contains("/operations/") {
                    match &s.operation {
                        Some(id) if path.ends_with(id) => {
                            (200, serde_json::json!({"status":s.status}))
                        }
                        _ if s.missing_as_404 => (404, serde_json::json!({})),
                        _ => (200, serde_json::json!({"status":"not_found"})),
                    }
                } else if path.ends_with("/operations") {
                    (200, serde_json::json!({"total":0,"operations":[]}))
                } else if method == "DELETE" && path.contains("/documents/") {
                    s.deletes += 1;
                    (200, serde_json::json!({"document_deleted":1}))
                } else if method == "GET" && path.contains("/mental-models/") {
                    s.model_reads.push(path.to_string());
                    match &s.page {
                        Some(text) => (200, serde_json::json!({"content":text})),
                        None => (404, serde_json::json!({})),
                    }
                } else if path.ends_with("/mental-models") {
                    let items = if s.has_model {
                        vec![serde_json::json!({"id":"fixture-model"})]
                    } else {
                        vec![]
                    };
                    (200, serde_json::json!({"total":items.len(),"items":items}))
                } else if path.ends_with("/refresh") {
                    assert_eq!(body["mode"], "full");
                    s.refresh_posts += 1;
                    s.refresh_status = "processing".into();
                    (200, serde_json::json!({"operation_id":"refresh-fixture"}))
                } else {
                    (200, serde_json::json!({}))
                };
                let body = response.to_string();
                write!(stream,"HTTP/1.1 {code} fixture\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
            }
        });
        Self {
            url,
            state,
            stop,
            thread: Some(thread),
        }
    }
}
impl Drop for FaultApi {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}
pub(crate) fn config(directory: &std::path::Path, url: &str) -> zeroclaw_config::schema::Config {
    let mut c = zeroclaw_config::schema::Config {
        data_dir: directory.into(),
        ..Default::default()
    };
    c.memory.backend = "hindsight".into();
    c.memory.hindsight.mode = zeroclaw_config::hindsight::RuntimeMode::External;
    c.memory.hindsight.api_url = url.into();
    c.channels.session_persistence = false;
    c.channels.session_backend = "jsonl".into();
    let mut agent = zeroclaw_config::schema::AliasedAgentConfig::default();
    agent.memory.backend = zeroclaw_config::multi_agent::MemoryBackendKind::Hindsight;
    c.agents.insert("fixture".into(), agent);
    c
}

async fn capture(live: &LiveConfigHandle, index: usize, padding: usize) {
    let scope = PrincipalScope::new("fixture-owner").with_agent(Some("fixture".into()));
    super::super::queue::enqueue(
        live,
        &scope,
        "chat",
        super::super::queue::CompletedTurn {
            turn: &format!("turn-{index}"),
            user: &format!("message-{index} {}", "x".repeat(padding)),
            corrections: &[],
            assistant: "Received",
        },
    )
    .await
    .unwrap();
}
#[tokio::test]
async fn uncertain_acknowledgment_and_restart_reconcile_without_duplicate_retention() {
    let server = FaultApi::start();
    server.state.lock().unwrap().drop_ack = true;
    let dir = tempfile::tempdir().unwrap();

    let live = zeroclaw_config::live::LiveConfig::new(config(dir.path(), &server.url));
    capture(&live.handle(), 0, 0).await;
    tick(&live.handle()).await.unwrap();
    let operation = server.state.lock().unwrap().operation.clone().unwrap();
    assert_eq!(
        Ledger::open(dir.path()).unwrap().delivery_counts().unwrap()["failed"],
        1
    );
    drop(live);
    server.state.lock().unwrap().status = "completed".into();
    let reopened = Ledger::open(dir.path()).unwrap();
    assert_eq!(reopened.retry_pending().unwrap(), 1);
    drop(reopened);
    let restarted = zeroclaw_config::live::LiveConfig::new(config(dir.path(), &server.url));
    tick(&restarted.handle()).await.unwrap();
    let ledger = Ledger::open(dir.path()).unwrap();
    assert_eq!(ledger.delivery_counts().unwrap()["completed"], 1);
    assert_eq!(
        ledger.status(&operation).unwrap().as_deref(),
        Some("completed")
    );
    assert_eq!(server.state.lock().unwrap().retain_posts, 1);
    assert!(!dir.path().join("brain.db").exists());
}

#[tokio::test]
async fn deferred_explicit_note_returns_without_extraction_and_existing_recall_remains_available() {
    let server = FaultApi::start();
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path(), &server.url);
    cfg.memory.hindsight.retention.deferred = true;
    let live = zeroclaw_config::live::LiveConfig::new(cfg.clone());
    let memory = HindsightMemory::new(
        &cfg.memory.hindsight,
        dir.path(),
        Some("fixture"),
        Some(live.handle()),
    )
    .unwrap();
    let scope = PrincipalScope::new("fixture-owner").with_agent(Some("fixture".into()));
    memory
        .retain_scoped(
            &scope,
            "fixture-note",
            "The fictional Larch project uses SQLite.",
            zeroclaw_api::memory_traits::MemoryCategory::Core,
            None,
        )
        .await
        .unwrap();
    assert_eq!(server.state.lock().unwrap().retain_posts, 0);
    let facts = memory
        .recall_scoped(
            &scope,
            "Which database?",
            5,
            None,
            (None, None),
            zeroclaw_api::memory_traits::ContextRecallMode::Standard,
        )
        .await
        .unwrap();
    assert_eq!(facts.len(), 1);
    assert_eq!(server.state.lock().unwrap().recall_posts, 1);
    assert_eq!(server.state.lock().unwrap().retain_posts, 0);
    let ledger = Ledger::open(dir.path()).unwrap();
    assert_eq!(ledger.diagnostics().unwrap()["pending_notes"], 1);
    ledger
        .set_retention_control(&super::super::retention::Control::Draining {
            until: chrono::Utc::now().timestamp() + 60,
        })
        .unwrap();
    tick(&live.handle()).await.unwrap();
    assert_eq!(server.state.lock().unwrap().retain_posts, 1);
}

#[tokio::test]
async fn missing_batch_receipt_reuses_ordered_membership_without_absorbing_new_turns() {
    for missing_as_404 in [true, false] {
        let server = FaultApi::start();
        server.state.lock().unwrap().drop_ack = true;
        let dir = tempfile::tempdir().unwrap();
        let live = zeroclaw_config::live::LiveConfig::new(config(dir.path(), &server.url));
        for i in 0..3 {
            capture(&live.handle(), i, 0).await;
        }
        tick(&live.handle()).await.unwrap();
        let original = server.state.lock().unwrap().operation.clone().unwrap();
        let ledger = Ledger::open(dir.path()).unwrap();
        capture(&live.handle(), 3, 0).await;
        server.state.lock().unwrap().missing_as_404 = missing_as_404;
        server.state.lock().unwrap().operation = None;
        ledger.retry_pending().unwrap();
        tick(&live.handle()).await.unwrap();
        let state = server.state.lock().unwrap();
        assert_eq!(state.retain_posts, 2);
        for request in &state.retained {
            assert_eq!(request["operation_id"], original);
            let text = request["items"][0]["content"].as_str().unwrap();
            assert!(
                text.find("message-0").unwrap() < text.find("message-1").unwrap()
                    && text.find("message-1").unwrap() < text.find("message-2").unwrap()
            );
            assert!(!text.contains("message-3"));
        }
    }
}
#[tokio::test]
async fn rejected_turn_releases_body_and_does_not_block_later_turns() {
    let server = FaultApi::start();
    let dir = tempfile::tempdir().unwrap();
    let live = zeroclaw_config::live::LiveConfig::new(config(dir.path(), &server.url));
    let handle = live.handle();
    let scope = PrincipalScope::new("fixture-owner").with_agent(Some("fixture".into()));
    super::super::queue::enqueue(
        &handle,
        &scope,
        "chat",
        super::super::queue::CompletedTurn {
            turn: "blocked",
            user: "cat .env",
            corrections: &[],
            assistant: "Received",
        },
    )
    .await
    .unwrap();
    capture(&handle, 1, 0).await;
    capture(&handle, 2, 0).await;
    tick(&handle).await.unwrap();
    let ledger = Ledger::open(dir.path()).unwrap();
    assert_eq!(ledger.delivery_counts().unwrap().get("skipped"), Some(&1));
    let released: bool = ledger.queue_connection().unwrap().query_row(
        "SELECT body IS NULL FROM queued_turns JOIN deliveries USING(terminal) WHERE status='skipped'",
        [], |row| row.get(0)).unwrap();
    assert!(released);
    tick(&handle).await.unwrap();
    let state = server.state.lock().unwrap();
    assert_eq!(state.retain_posts, 1);
    let text = state.retained[0]["items"][0]["content"].as_str().unwrap();
    assert!(!text.contains("cat .env"));
    assert!(text.find("message-1").unwrap() < text.find("message-2").unwrap());
    assert_eq!(ledger.retry_pending().unwrap(), 2);
}

#[tokio::test]
async fn batches_bound_turn_count_and_bytes() {
    for (count, padding, expected) in [
        (MAX_APPEND_TURNS + 1, 0, MAX_APPEND_TURNS),
        (3, MAX_APPEND_BYTES / 2, 1),
    ] {
        let server = FaultApi::start();
        let dir = tempfile::tempdir().unwrap();
        let live = zeroclaw_config::live::LiveConfig::new(config(dir.path(), &server.url));
        for i in 0..count {
            capture(&live.handle(), i, padding).await;
        }
        tick(&live.handle()).await.unwrap();
        let state = server.state.lock().unwrap();
        let text = state.retained[0]["items"][0]["content"].as_str().unwrap();
        assert_eq!(text.matches("message-").count(), expected);
    }
}
#[tokio::test]
async fn consolidation_coalesces_after_restart_and_respects_admission() {
    let server = FaultApi::start();
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path(), &server.url);
    cfg.memory.hindsight.retention.deferred = true;
    let live = zeroclaw_config::live::LiveConfig::new(cfg);
    let ledger = Ledger::open(dir.path()).unwrap();
    let agent = ledger.agent("fixture").unwrap();
    let bank = ledger
        .bank(&agent, "fixture", &PrincipalScope::new("owner"), "{agent}")
        .unwrap();
    for doc in ["one", "two"] {
        let id = ledger.operation(&bank, doc, doc).unwrap();
        ledger.record_status(&id, "completed", true).unwrap();
    }
    drop(ledger);
    let db = rusqlite::Connection::open(dir.path().join("hindsight/delivery.db")).unwrap();
    assert_eq!(
        db.execute("UPDATE pending_consolidation SET changed=0", [])
            .unwrap(),
        1
    );
    drop(db);
    let ledger = Ledger::open(dir.path()).unwrap();
    consolidate(&live.handle(), &ledger).await.unwrap();
    assert_eq!(server.state.lock().unwrap().consolidation_posts, 0);
    ledger
        .set_retention_control(&super::super::retention::Control::Draining {
            until: chrono::Utc::now().timestamp() + 60,
        })
        .unwrap();
    consolidate(&live.handle(), &ledger).await.unwrap();
    consolidate(&live.handle(), &ledger).await.unwrap();
    assert_eq!(server.state.lock().unwrap().consolidation_posts, 1);
}

#[tokio::test]
async fn disabled_agent_cannot_drain_pending_turns_after_restart() {
    let server = FaultApi::start();
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path(), &server.url);
    let live = zeroclaw_config::live::LiveConfig::new(cfg.clone());
    capture(&live.handle(), 0, 0).await;
    drop(live);
    cfg.agents.get_mut("fixture").unwrap().enabled = false;
    let restarted = zeroclaw_config::live::LiveConfig::new(cfg);
    tick(&restarted.handle()).await.unwrap();
    assert_eq!(server.state.lock().unwrap().retain_posts, 0);
    let ledger = Ledger::open(dir.path()).unwrap();
    assert_eq!(ledger.delivery_counts().unwrap()["failed"], 1);
}

#[tokio::test]
async fn failed_extraction_retries_original_operation_without_resubmitting_text() {
    let server = FaultApi::start();
    let dir = tempfile::tempdir().unwrap();
    let live = zeroclaw_config::live::LiveConfig::new(config(dir.path(), &server.url));
    capture(&live.handle(), 0, 0).await;
    tick(&live.handle()).await.unwrap();
    server.state.lock().unwrap().status = "failed".into();
    Ledger::open(dir.path()).unwrap().retry_pending().unwrap();
    tick(&live.handle()).await.unwrap();
    let state = server.state.lock().unwrap();
    assert_eq!(state.retain_posts, 1);
    assert_eq!(state.retry_posts, 1);
}
