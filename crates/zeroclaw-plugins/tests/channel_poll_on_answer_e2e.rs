//! End-to-end proof that the channel listener polls a plugin when one of its
//! `wasi:http` requests is answered, and that this cannot become a busy loop.
//!
//! A real WASM channel component leaves real requests open between polls, to a
//! listener in this process, and the host's own `listen` loop drives it.
//! Nothing is stubbed and no clock is faked, so both tests judge timing only
//! against what the listener itself just did: a pause it was seen to take, and
//! the shortest pause it ever takes.
//!
//! The fixture is a workspace member built on demand into its own target
//! directory so the nested Cargo invocation cannot contend with this test
//! process's build lock.

#![cfg(feature = "plugins-wasm-cranelift")]

mod support;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use zeroclaw_api::channel::Channel;
use zeroclaw_plugins::component::PluginLimits;
use zeroclaw_plugins::config::{PluginConfigResolver, resolve_plugin_config};
use zeroclaw_plugins::egress::{EgressHostService, EgressPolicy, EgressPolicyResolver};
use zeroclaw_plugins::endpoint::PluginChannelEndpoint;
use zeroclaw_plugins::instance::PluginInstanceScope;
use zeroclaw_plugins::services::PluginHostServices;
use zeroclaw_plugins::wasm_channel::WasmChannel;
use zeroclaw_plugins::{PluginCapability, PluginManifest, PluginPermission};

use support::{admit_fixture, state_service};

// ── fixture provisioning ──────────────────────────────────────────

fn fixture() -> PathBuf {
    static FIXTURE: OnceLock<PathBuf> = OnceLock::new();
    FIXTURE
        .get_or_init(|| {
            let fixture_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/channel-open-request-fixture");
            let target_dir =
                PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("channel-open-request-fixture");
            let status = Command::new(env!("CARGO"))
                .current_dir(&fixture_dir)
                .args([
                    "build",
                    "--locked",
                    "--quiet",
                    "--package",
                    "zeroclaw-channel-open-request-plugin-fixture",
                    "--target",
                    "wasm32-wasip2",
                    "--target-dir",
                ])
                .arg(&target_dir)
                .status()
                .expect("run Cargo for the open-request channel fixture");
            assert!(
                status.success(),
                "open-request fixture must build; install the wasm32-wasip2 target"
            );

            let wasm = target_dir
                .join("wasm32-wasip2/debug/zeroclaw_channel_open_request_plugin_fixture.wasm");
            assert!(wasm.is_file(), "open-request fixture WASM was not produced");
            wasm
        })
        .clone()
}

fn manifest() -> PluginManifest {
    PluginManifest {
        name: "channel-open-request-fixture".to_string(),
        version: "0.0.0".to_string(),
        description: None,
        author: None,
        wasm_path: Some("channel-open-request-fixture.wasm".to_string()),
        wasm_sha256: None,
        capabilities: vec![PluginCapability::Channel],
        provides: None,
        permissions: vec![PluginPermission::ConfigRead, PluginPermission::HttpClient],
        config_schema: Some(serde_json::json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "held_url": {"type": "string"},
                "mark_url": {"type": "string"},
                "chatter_url": {"type": "string"}
            }
        })),
        signature: None,
        publisher_key: None,
        egress: Default::default(),
    }
}

/// A channel built from the fixture with `config`, allowed to reach loopback
/// and nothing else, with every sender admitted.
async fn channel(config: &[(&str, String)]) -> WasmChannel {
    let manifest = manifest();
    let values: HashMap<String, String> = config
        .iter()
        .map(|(key, value)| ((*key).to_string(), value.clone()))
        .collect();
    let services = {
        let manifest = manifest.clone();
        PluginHostServices::new(
            PluginConfigResolver::new(move |scope| {
                resolve_plugin_config(&manifest, scope, Some(&values))
            }),
            state_service(),
        )
    };
    let scope = PluginInstanceScope::from_manifest(
        &manifest,
        PluginCapability::Channel,
        "main",
        manifest.permissions.iter().copied(),
    )
    .expect("admit fixture scope");
    let endpoint = PluginChannelEndpoint::new(scope, "plugin").expect("bind fixture endpoint");
    let limits = PluginLimits {
        call_fuel: 1_000_000_000,
        max_memory_bytes: 64 * 1024 * 1024,
        max_table_elements: 10_000,
        max_instances: 32,
        call_timeout: Duration::from_secs(30),
    };
    // Loopback is a blocked address class above the allowlist, so the grant
    // names it twice: as a destination and as a private carveout.
    let loopback = vec!["127.0.0.1".to_string()];
    let egress = EgressHostService::new(EgressPolicyResolver::new(move |_| {
        EgressPolicy::new(&loopback, &loopback, &[], 256)
    }));
    WasmChannel::from_wasm(
        endpoint,
        &admit_fixture(&fixture(), &manifest),
        &services,
        limits,
        Some(egress),
    )
    .await
    .expect("instantiate fixture channel")
    .with_sender_authorizer(Arc::new(|_| true))
}

// ── local test server ─────────────────────────────────────────────

/// What the held request is answered with. The guest repeats the header in
/// its message, which ties the message to this answer.
const HELD_TOKEN: &str = "answered-while-the-listener-paused";

const CHATTER_RESPONSE: &str =
    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";

#[derive(Default)]
struct Seen {
    /// When each marked poll's request arrived, in order.
    marks: Vec<Instant>,
    /// When the held request was answered.
    answered: Option<Instant>,
    /// When each chatter request arrived, in order.
    chatter: Vec<Instant>,
}

struct TestServer {
    port: u16,
    seen: Arc<Mutex<Seen>>,
}

impl TestServer {
    /// A minimal HTTP/1.1 responder on raw `std::net`, as in the egress tests:
    /// the server should add no machinery of its own.
    ///
    /// - `/held` is kept open and answered when the second mark arrives.
    /// - `/mark` is recorded and never answered, so a mark can never be what
    ///   wakes the listener.
    /// - `/chatter` is recorded and answered at once.
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback test server");
        let port = listener.local_addr().expect("local addr").port();
        let seen = Arc::new(Mutex::new(Seen::default()));
        let record = Arc::clone(&seen);

        std::thread::spawn(move || {
            let mut held: Option<TcpStream> = None;
            let mut unanswered: Vec<TcpStream> = Vec::new();
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                // Read just past the request head; the fixture sends no body.
                let mut buf = [0_u8; 2048];
                let read = stream.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..read]);
                let target = head.split_whitespace().nth(1).unwrap_or_default();
                let arrived = Instant::now();
                let mut seen = record.lock().expect("lock test server record");

                if target == "/held" {
                    held = Some(stream);
                } else if target.starts_with("/mark") {
                    seen.marks.push(arrived);
                    unanswered.push(stream);
                    if seen.marks.len() == 2
                        && let Some(mut held) = held.take()
                    {
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nX-Held: {HELD_TOKEN}\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                        );
                        let _ = held.write_all(response.as_bytes());
                        let _ = held.flush();
                        seen.answered = Some(Instant::now());
                    }
                } else if target == "/chatter" {
                    seen.chatter.push(arrived);
                    let _ = stream.write_all(CHATTER_RESPONSE.as_bytes());
                    let _ = stream.flush();
                }
            }
        });

        Self { port, seen }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn seen<T>(&self, read: impl FnOnce(&Seen) -> T) -> T {
        read(&self.seen.lock().expect("lock test server record"))
    }
}

// ── a poll when the answer comes ──────────────────────────────────

/// A request the guest left open is answered just after the listener starts a
/// pause, and the guest's message arrives before that pause could have ended.
///
/// The guest marks two polls in a row. The time between the marks is one
/// ordinary pause, as this run of the listener took it. The answer is released
/// on the second mark, when the next pause, which is never shorter, has just
/// begun. Without the wake the answer is collected by the poll that follows
/// that pause, so the message takes at least one such pause to arrive. A
/// listener that polls when the answer comes delivers it sooner.
#[tokio::test]
async fn an_answered_request_is_collected_before_the_pause_ends() {
    let server = TestServer::start();
    let channel = channel(&[
        ("held_url", server.url("/held")),
        ("mark_url", server.url("/mark")),
    ])
    .await;

    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let listener = zeroclaw_spawn::spawn!(async move { channel.listen(tx).await });
    let message = tokio::time::timeout(Duration::from_secs(20), rx.recv())
        .await
        .expect("the guest's message arrives")
        .expect("listener remains connected");
    let arrived = Instant::now();

    assert!(
        message
            .content
            .starts_with(&format!("held:status=200 token={HELD_TOKEN} ")),
        "the message must come from the answer to the held request; got: {}",
        message.content
    );

    let (marks, answered) = server.seen(|seen| (seen.marks.clone(), seen.answered));
    let answered = answered.expect("the held request was answered");
    assert_eq!(marks.len(), 2, "the guest marks two polls");
    let pause = marks[1].duration_since(marks[0]);
    assert!(
        pause >= Duration::from_millis(100),
        "the listener's pause between the marked polls ({pause:?}) is too short to tell a poll \
         made ahead of the pause from an ordinary one; mark later polls in the fixture"
    );
    let waited = arrived.saturating_duration_since(answered);
    assert!(
        waited < pause,
        "the answer was collected {waited:?} after it was sent, but the listener had just begun \
         a pause of at least {pause:?}: it did not poll when the answer came"
    );

    // One answer, one message.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(rx.try_recv().is_err(), "the answer is delivered once");

    listener.abort();
}

// ── pacing ────────────────────────────────────────────────────────

/// The listener's shortest pause. A poll that follows the one before it sooner
/// than this was made ahead of the pause.
const SHORTEST_PAUSE: Duration = Duration::from_millis(50);

/// The most polls the listener makes ahead of one pause.
const MOST_AHEAD: usize = 8;

/// A guest that opens a request on every poll, each answered at once, gives the
/// listener a reason to poll again after every poll. It gets eight polls ahead
/// of each pause and then the pause in full.
#[tokio::test]
async fn a_guest_whose_requests_keep_being_answered_is_still_paced() {
    // Two full rounds of polls ahead of a pause, and the pauses between them.
    const POLLS: usize = 2 * (MOST_AHEAD + 1) + 2;

    let server = TestServer::start();
    let channel = channel(&[("chatter_url", server.url("/chatter"))]).await;

    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let listener = zeroclaw_spawn::spawn!(async move { channel.listen(tx).await });

    let polls = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let polls = server.seen(|seen| seen.chatter.clone());
            if polls.len() >= POLLS {
                return polls;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the guest keeps being polled");
    listener.abort();

    let gaps: Vec<Duration> = polls
        .windows(2)
        .map(|pair| pair[1].duration_since(pair[0]))
        .collect();
    assert!(
        !gaps
            .windows(MOST_AHEAD + 1)
            .any(|run| run.iter().all(|gap| *gap < SHORTEST_PAUSE)),
        "more than {MOST_AHEAD} polls in a row were made ahead of the pause; time between \
         polls: {gaps:?}"
    );
    assert!(
        gaps.iter().any(|gap| *gap >= SHORTEST_PAUSE),
        "the listener never paused; time between polls: {gaps:?}"
    );
}
