//! `[agents.<alias>.memory] auto_recall = false` turns off the recalled
//! `[Memory context]` block for that agent.
//!
//! This launches the production binary in interactive mode against a local
//! OpenAI-compatible mock and reads the memory block from the provider
//! request. The memories are stored beforehand through the same per-agent
//! memory factory the binary opens, in the install's data directory.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeroclaw_memory::{MEMORY_CONTEXT_CLOSE, MEMORY_CONTEXT_OPEN, MemoryCategory};

const ALPHA: &str = "AUTO-RECALL-ALPHA-4B2F";
const BRAVO: &str = "AUTO-RECALL-BRAVO-D817";
/// The interactive turn. Both stored memories share its `quasarwidget` term.
const TURN: &str = "list the quasarwidget codes";

#[tokio::test]
async fn auto_recall_off_sends_no_memory_block() {
    let root = tempfile::tempdir().expect("temporary test root");
    let config_dir = root.path().join("config");
    let home = root.path().join("home");
    for dir in [&config_dir, &home] {
        std::fs::create_dir(dir).expect("create a test directory");
    }
    // Seeding never contacts the provider; each run rewrites the config with
    // its own mock's address.
    write_config(&config_dir, "http://127.0.0.1:9", true, false);
    seed_memories(&config_dir).await;

    let off = first_turn_request(&config_dir, &home, false, false)
        .await
        .provider;
    let on = first_turn_request(&config_dir, &home, true, false)
        .await
        .provider;

    // Control: with the default, both memories are injected, which proves
    // they reach the REPL's recall.
    let on_message = last_user_message(&on);
    assert_eq!(
        memory_entries(&on_message).len(),
        2,
        "with auto_recall on both seeded memories must be injected:\n{on_message}"
    );

    let off_message = last_user_message(&off);
    assert!(
        !off_message.contains(MEMORY_CONTEXT_OPEN),
        "auto_recall = false must not inject a memory block:\n{off_message}"
    );
    let body = off.to_string();
    assert_eq!(
        body.matches(ALPHA).count() + body.matches(BRAVO).count(),
        0,
        "no seeded memory may reach the provider with auto_recall = false:\n{body}"
    );
    assert!(
        off_message.ends_with(TURN),
        "the user's own message must still be sent:\n{off_message}"
    );
}

/// With the external rerank stage configured, a turn with `auto_recall = false`
/// never sends memory text to the rerank endpoint; with recall on, the same
/// install calls it once and still injects both memories.
#[tokio::test]
async fn auto_recall_off_never_calls_the_external_reranker() {
    let root = tempfile::tempdir().expect("temporary test root");
    let config_dir = root.path().join("config");
    let home = root.path().join("home");
    for dir in [&config_dir, &home] {
        std::fs::create_dir(dir).expect("create a test directory");
    }
    write_config(&config_dir, "http://127.0.0.1:9", true, true);
    seed_memories(&config_dir).await;

    let off = first_turn_request(&config_dir, &home, false, true).await;
    let on = first_turn_request(&config_dir, &home, true, true).await;

    // Control: with recall on, the endpoint orders the two candidates and
    // both are injected.
    assert_eq!(
        on.rerank_calls, 1,
        "with auto_recall on the external reranker must be called once"
    );
    let on_message = last_user_message(&on.provider);
    assert_eq!(
        memory_entries(&on_message).len(),
        2,
        "with auto_recall on both seeded memories must be injected:\n{on_message}"
    );

    assert_eq!(
        off.rerank_calls, 0,
        "auto_recall = false must not send memory text to the rerank endpoint"
    );
    let off_message = last_user_message(&off.provider);
    assert!(
        !off_message.contains(MEMORY_CONTEXT_OPEN),
        "auto_recall = false must not inject a memory block:\n{off_message}"
    );
}

/// Writes the install config. `auto_recall` sets the default agent's
/// `[agents.default.memory] auto_recall`; `external_rerank` turns on the
/// external rerank stage at `<provider_uri>/v1/rerank`, from two candidates.
fn write_config(config_dir: &Path, provider_uri: &str, auto_recall: bool, external_rerank: bool) {
    let rerank = if external_rerank {
        format!(
            r#"rerank_enabled = true
rerank_strategy = "external"
rerank_threshold = 2

[memory.external_rerank]
endpoint = "{provider_uri}/v1/rerank"
allow_private_endpoint = true
"#
        )
    } else {
        String::new()
    };
    std::fs::write(
        config_dir.join("config.toml"),
        format!(
            r#"schema_version = 4
locale = "en"

[reliability]
provider_retries = 0
provider_backoff_ms = 0

# Autosave stores the turn's own text before recall, where it would take a
# recall slot and then be dropped from the block. The 0.0 floor keeps every
# recalled entry: BM25 scores over two rows are not a stable relevance signal.
[memory]
auto_save = false
min_relevance_score = 0.0
{rerank}

[risk_profiles.default]

[runtime_profiles.default]

[providers.models.custom.mock]
api_key = "test-key"
uri = "{provider_uri}"
model = "test-model"
native_tools = false
wire_api = "chat_completions"

[agents.default]
model_provider = "custom.mock"
risk_profile = "default"
runtime_profile = "default"

[agents.default.memory]
auto_recall = {auto_recall}
"#
        ),
    )
    .expect("write test config");
}

/// Stores two memories that both match [`TURN`], through the per-agent memory
/// factory the binary uses, so the rows carry the `default` agent's identity.
///
/// Without `--session-state-file` the REPL recalls once with no session scope
/// and drops Conversation entries, so the rows are Core with no session.
async fn seed_memories(config_dir: &Path) {
    let raw = std::fs::read_to_string(config_dir.join("config.toml")).expect("read test config");
    // Unlike the binary's config load, this applies no `ZEROCLAW_*`
    // environment overrides, so the test's environment cannot change it.
    let mut config =
        zeroclaw_config::migration::migrate_to_current(&raw).expect("parse test config");
    // `--config-dir <dir>` keeps the install's databases under `<dir>/data`.
    config.data_dir = config_dir.join("data");
    let memory = zeroclaw_memory::create_memory_for_agent(&config, "default", None)
        .await
        .expect("open the default agent's memory");
    for (key, marker) in [("probe_alpha", ALPHA), ("probe_bravo", BRAVO)] {
        memory
            .store(
                key,
                &format!("quasarwidget code {marker}"),
                MemoryCategory::Core,
                None,
            )
            .await
            .expect("store a seeded memory");
    }
}

/// What one interactive turn sent out.
struct TurnRequests {
    /// The body of the turn's first provider request.
    provider: serde_json::Value,
    /// How many requests reached the rerank endpoint.
    rerank_calls: usize,
}

/// Runs one interactive turn and `/quit` with the given `auto_recall`, and
/// returns what the turn sent to the provider and the rerank endpoint.
async fn first_turn_request(
    config_dir: &Path,
    home: &Path,
    auto_recall: bool,
    external_rerank: bool,
) -> TurnRequests {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/rerank"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [
                {"index": 0, "relevance_score": 0.9},
                {"index": 1, "relevance_score": 0.8}
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(|request: &wiremock::Request| {
            let body: serde_json::Value =
                serde_json::from_slice(&request.body).expect("provider request JSON");
            if body["stream"] == true {
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(format!(
                        "data: {}\n\ndata: [DONE]\n\n",
                        serde_json::json!({
                            "choices": [{"delta": {"content": "Noted."}, "finish_reason": "stop"}]
                        })
                    ))
            } else {
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "choices": [{"message": {"content": "Noted."}}]
                }))
            }
        })
        .mount(&server)
        .await;
    write_config(config_dir, &server.uri(), auto_recall, external_rerank);

    // The child starts from an empty environment: an inherited `ZEROCLAW_*`
    // variable overrides the fixture config (`ZEROCLAW_memory__auto_save`, for
    // one), and the developer's HOME must not reach the run. It keeps PATH
    // and, on Windows, SystemRoot, without which sockets fail to initialize.
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_zeroclaw"));
    command.env_clear().env("HOME", home).env("RUST_LOG", "off");
    for key in ["PATH", "SystemRoot"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let mut child = command
        .current_dir(config_dir)
        .arg("--config-dir")
        .arg(config_dir)
        .args(["agent", "--agent", "default"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("start interactive zeroclaw agent");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(format!("{TURN}\n/quit\n").as_bytes())
        .await
        .expect("send one interactive turn and quit");
    let output = tokio::time::timeout(Duration::from_secs(90), child.wait_with_output())
        .await
        .expect("interactive CLI must finish within 90 seconds")
        .expect("wait for interactive zeroclaw agent");
    assert!(
        output.status.success(),
        "interactive CLI must exit successfully\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = server.received_requests().await.expect("recorded requests");
    let rerank_calls = requests
        .iter()
        .filter(|request| request.url.path() == "/v1/rerank")
        .count();
    let first = requests
        .iter()
        .find(|request| request.url.path() == "/chat/completions")
        .expect("the interactive turn must reach the provider");
    TurnRequests {
        provider: serde_json::from_slice(&first.body).expect("provider request JSON"),
        rerank_calls,
    }
}

/// The newest user message in a chat-completions request body.
fn last_user_message(body: &serde_json::Value) -> String {
    body["messages"]
        .as_array()
        .expect("chat messages")
        .iter()
        .rev()
        .find(|message| message["role"] == "user")
        .and_then(|message| message["content"].as_str())
        .expect("a text user message")
        .to_string()
}

/// The entry lines of the memory block at the front of a user message.
fn memory_entries(message: &str) -> Vec<&str> {
    let Some(block) = message.strip_prefix(MEMORY_CONTEXT_OPEN) else {
        return Vec::new();
    };
    let (block, _) = block
        .split_once(MEMORY_CONTEXT_CLOSE)
        .expect("the memory block must close");
    block
        .lines()
        .filter(|line| line.starts_with("- "))
        .collect()
}
