//! The interactive `zeroclaw agent` REPL injects at most the agent's
//! runtime-profile `memory_recall_limit` memories into a turn.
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

const ALPHA: &str = "RECALL-LIMIT-ALPHA-6E1D";
const BRAVO: &str = "RECALL-LIMIT-BRAVO-93C4";
/// The interactive turn. Both stored memories share its `quasarwidget` term.
const TURN: &str = "list the quasarwidget codes";

#[tokio::test]
async fn interactive_agent_honors_runtime_profile_memory_recall_limit() {
    let root = tempfile::tempdir().expect("temporary test root");
    let config_dir = root.path().join("config");
    let home = root.path().join("home");
    for dir in [&config_dir, &home] {
        std::fs::create_dir(dir).expect("create a test directory");
    }
    // Seeding never contacts the provider; each run rewrites the config with
    // its own mock's address.
    write_config(&config_dir, "http://127.0.0.1:9", None, false);
    seed_memories(&config_dir).await;

    // The limited run goes first, so it reads exactly the seeded store.
    let limited = first_turn_request(&config_dir, &home, Some(1), false).await;
    let control = first_turn_request(&config_dir, &home, None, false).await;

    // Control: the default limit injects both memories, which proves both
    // reach the REPL's recall and pass the relevance floor.
    let control_message = last_user_message(&control);
    let control_entries = memory_entries(&control_message);
    assert_eq!(
        control_entries.len(),
        2,
        "with the default recall limit both seeded memories must be injected; \
         got {} memory entries in:\n{control_message}",
        control_entries.len()
    );
    assert!(
        [ALPHA, BRAVO]
            .iter()
            .all(|marker| control_entries.iter().any(|entry| entry.contains(marker))),
        "the control turn must carry both seeded memories:\n{control_message}"
    );

    let limited_message = last_user_message(&limited);
    let limited_entries = memory_entries(&limited_message);
    assert_eq!(
        limited_entries.len(),
        1,
        "memory_recall_limit = 1 must inject exactly one memory entry; \
         got {} memory entries in:\n{limited_message}",
        limited_entries.len()
    );
    let body = limited.to_string();
    assert_eq!(
        body.matches(ALPHA).count() + body.matches(BRAVO).count(),
        1,
        "the limited request must carry exactly one seeded memory anywhere:\n{body}"
    );
    eprintln!("memory entries: control={control_entries:?} limited={limited_entries:?}");
}

/// With `auto_save` on, the REPL stores the turn's own input before
/// recall. That row matches the turn best and must not take the only slot
/// of `memory_recall_limit = 1`, leaving the block empty.
#[tokio::test]
async fn interactive_autosave_does_not_displace_the_only_recalled_memory() {
    let root = tempfile::tempdir().expect("temporary test root");
    let config_dir = root.path().join("config");
    let home = root.path().join("home");
    for dir in [&config_dir, &home] {
        std::fs::create_dir(dir).expect("create a test directory");
    }
    write_config(&config_dir, "http://127.0.0.1:9", None, true);
    seed_memories(&config_dir).await;

    let limited = first_turn_request(&config_dir, &home, Some(1), true).await;
    let limited_message = last_user_message(&limited);
    let limited_entries = memory_entries(&limited_message);
    assert_eq!(
        limited_entries.len(),
        1,
        "with auto_save on, memory_recall_limit = 1 must still inject one stored \
         memory; got {} memory entries in:\n{limited_message}",
        limited_entries.len()
    );
    assert!(
        [ALPHA, BRAVO]
            .iter()
            .any(|marker| limited_entries[0].contains(marker)),
        "the injected entry must be a seeded memory, not the turn's own input:\n{limited_message}"
    );
}

/// Writes the install config. `recall_limit` sets the agent's runtime-profile
/// `memory_recall_limit`; `None` leaves the default. `auto_save` sets
/// `memory.auto_save`.
fn write_config(
    config_dir: &Path,
    provider_uri: &str,
    recall_limit: Option<usize>,
    auto_save: bool,
) {
    let recall_limit = recall_limit
        .map(|limit| format!("memory_recall_limit = {limit}\n"))
        .unwrap_or_default();
    std::fs::write(
        config_dir.join("config.toml"),
        format!(
            r#"schema_version = 4
locale = "en"

[reliability]
provider_retries = 0
provider_backoff_ms = 0

# The 0.0 floor keeps every recalled entry: BM25 scores over two rows are
# not a stable relevance signal.
[memory]
auto_save = {auto_save}
min_relevance_score = 0.0

[risk_profiles.default]

[runtime_profiles.default]
{recall_limit}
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

/// Runs one interactive turn and `/quit` with the given recall limit, and
/// returns the body of the turn's first provider request.
async fn first_turn_request(
    config_dir: &Path,
    home: &Path,
    recall_limit: Option<usize>,
    auto_save: bool,
) -> serde_json::Value {
    let server = MockServer::start().await;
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
    write_config(config_dir, &server.uri(), recall_limit, auto_save);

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
    let first = requests
        .first()
        .expect("the interactive turn must reach the provider");
    serde_json::from_slice(&first.body).expect("provider request JSON")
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
