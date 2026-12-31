//! Exercise the REPL's command dispatch and immediate session write without
//! sending a normal chat turn or enabling automatic summaries.
use serde_json::{Value, json};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn interactive_compact_retries_and_persists_with_automatic_compaction_off() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {"message": "fixture rejected the first summary"}
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"role": "assistant", "content": "Middle summarized."}}]
        })))
        .mount(&server)
        .await;

    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("config.toml"),
        format!(
            r#"schema_version = 4
locale = "en"
[reliability]
provider_retries = 0
provider_backoff_ms = 0
[risk_profiles.default]
[runtime_profiles.default.context_compression]
enabled = false
protect_first_n = 1
[providers.models.custom.mock]
api_key = "fixture-only"
uri = "{}"
model = "test-model"
native_tools = false
wire_api = "chat_completions"
[agents.default]
model_provider = "custom.mock"
runtime_profile = "default"
risk_profile = "default"
"#,
            server.uri()
        ),
    )
    .unwrap();
    let session = root.path().join("session.json");
    let history = json!([
        {"role":"system", "content":"fixture system"},
        {"role":"user", "content":"opening prompt"},
        {"role":"assistant", "content":"opening answer"},
        {"role":"user", "content":"middle prompt"},
        {"role":"assistant", "content":"middle answer"},
        {"role":"user", "content":"newest prompt"},
        {"role":"assistant", "content":"newest answer"}
    ]);
    std::fs::write(
        &session,
        json!({"version":2, "history":history}).to_string(),
    )
    .unwrap();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_zeroclaw"));
    command
        .env_clear()
        .env("HOME", root.path())
        .env("RUST_LOG", "off");
    for key in ["PATH", "SystemRoot"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let mut child = command
        .current_dir(root.path())
        .arg("--config-dir")
        .arg(root.path())
        .args(["agent", "--agent", "default", "--session-state-file"])
        .arg(&session)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/help\n/compact\n/compact\n/compact\n/quit\n")
        .await
        .unwrap();
    let output = tokio::time::timeout(Duration::from_secs(90), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("/compact"), "{stdout}");
    assert!(stdout.contains("History is unchanged"), "{stdout}");
    assert!(stdout.contains("Estimated history tokens"), "{stdout}");
    assert!(stdout.contains("No turns to summarize"), "{stdout}");

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2, "the third request has no eligible turns");
    for request in requests {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let messages = body["messages"].to_string();
        assert!(messages.contains("middle prompt") && messages.contains("middle answer"));
        assert!(!messages.contains("opening prompt") && !messages.contains("newest prompt"));
        assert!(!messages.contains("/compact"));
    }
    let saved: Value = serde_json::from_slice(&std::fs::read(session).unwrap()).unwrap();
    assert_eq!(saved["history_has_trim_breadcrumb"], true);
    let rows = saved["history"].as_array().unwrap();
    assert_eq!(rows.len(), 6);
    assert!(
        rows[1]["content"]
            .as_str()
            .unwrap()
            .contains("<summary>\nMiddle summarized.\n</summary>")
    );
    let original = history.as_array().unwrap();
    assert_eq!(rows[2..4], original[1..3]);
    assert_eq!(rows[4..], original[5..]);
}
