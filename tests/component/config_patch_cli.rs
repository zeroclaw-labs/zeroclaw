//! Regression coverage for config patch output and standalone execution ownership.
//!
//! The CLI/HTTP parity test needs the in-process gateway router, whose
//! `AppState` and deps only exist under the `gateway` feature. Those items are
//! gated so the CLI-only tests still compile and run with the feature off.

#[cfg(feature = "gateway")]
use axum::{Router, routing::patch};
#[cfg(feature = "gateway")]
use std::collections::HashMap;
use std::process::{Command, Output, Stdio};
#[cfg(feature = "gateway")]
use std::sync::Arc;
#[cfg(feature = "gateway")]
use std::time::Duration;
#[cfg(feature = "gateway")]
use tower::ServiceExt;
#[cfg(feature = "gateway")]
use zeroclaw::gateway::{self, AppState};
#[cfg(feature = "gateway")]
use zeroclaw_api::attribution::Attributable;
use zeroclaw_config::schema::Config;
#[cfg(feature = "gateway")]
use zeroclaw_memory::NoneMemory;
#[cfg(feature = "gateway")]
use zeroclaw_providers::ModelProvider;
#[cfg(feature = "gateway")]
use zeroclaw_runtime::security::PairingGuard;

#[cfg(feature = "gateway")]
#[derive(Default)]
struct MockModelProvider;

#[cfg(feature = "gateway")]
#[async_trait::async_trait]
impl ModelProvider for MockModelProvider {
    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        Ok("ok".to_string())
    }
}

#[cfg(feature = "gateway")]
impl Attributable for MockModelProvider {
    fn role(&self) -> zeroclaw_api::attribution::Role {
        zeroclaw_api::attribution::Role::Provider(zeroclaw_api::attribution::ProviderKind::Model(
            zeroclaw_api::attribution::ModelProviderKind::Custom,
        ))
    }

    fn alias(&self) -> &str {
        "MockModelProvider"
    }
}

#[cfg(feature = "gateway")]
fn test_state(config: Config) -> AppState {
    let authority = zeroclaw_runtime::LiveConfigAuthority::new(config);
    let memory: Arc<dyn zeroclaw_memory::Memory> =
        Arc::new(NoneMemory::new("config-patch-cli-test"));
    AppState {
        config: authority.live_handle(),
        config_authority: authority.clone(),
        agent_lifecycle: authority.agent_lifecycle(),
        model_provider: Arc::new(MockModelProvider),
        model: "test-model".into(),
        temperature: None,
        mem: memory.clone(),
        memory_strategy: Arc::new(
            zeroclaw_runtime::agent::memory_strategy::DefaultMemoryStrategy::with_config(
                memory,
                zeroclaw_config::schema::MemoryConfig::default(),
                std::path::PathBuf::new(),
            ),
        ),
        auto_save: false,
        pairing: Arc::new(PairingGuard::new(
            false,
            &[],
            zeroclaw_config::pairing::PairingCodePolicy::default(),
        )),
        trust_forwarded_headers: false,
        rate_limiter: Arc::new(gateway::GatewayRateLimiter::new(100, 100, 100)),
        auth_limiter: Arc::new(gateway::auth_rate_limit::AuthRateLimiter::new()),
        idempotency_store: Arc::new(gateway::IdempotencyStore::new(
            Duration::from_secs(300),
            1000,
        )),
        #[cfg(feature = "channel-whatsapp-cloud")]
        whatsapp: HashMap::new(),
        #[cfg(feature = "channel-whatsapp-cloud")]
        whatsapp_app_secret: HashMap::new(),
        #[cfg(feature = "channel-linq")]
        linq: HashMap::new(),
        #[cfg(feature = "channel-linq")]
        linq_signing_secrets: HashMap::new(),
        #[cfg(feature = "channel-sendblue")]
        sendblue: HashMap::new(),
        #[cfg(feature = "channel-sendblue")]
        sendblue_signing_secrets: HashMap::new(),
        #[cfg(feature = "channel-nextcloud")]
        nextcloud_talk: HashMap::new(),
        #[cfg(feature = "channel-nextcloud")]
        nextcloud_talk_webhook_secret: HashMap::new(),
        #[cfg(feature = "channel-email")]
        gmail_push: None,
        observer: Arc::new(zeroclaw_runtime::observability::NoopObserver),
        tools_registry: Arc::new(Vec::new()),
        tools_registry_by_agent: Arc::new(HashMap::new()),
        cost_tracker: None,
        event_tx: tokio::sync::broadcast::channel(16).0,
        event_buffer: Arc::new(gateway::sse::EventBuffer::new(16)),
        shutdown_tx: tokio::sync::watch::channel(false).0,
        reload_tx: None,
        node_registry: Arc::new(gateway::nodes::NodeRegistry::new(16)),
        mdns_peer_registry: gateway::nodes::mdns::MdnsPeerRegistry::default(),
        path_prefix: String::new(),
        web_dist_dir: None,
        session_backend: None,
        session_queue: Arc::new(gateway::session_queue::SessionActorQueue::new(8, 30, 600)),
        device_registry: None,
        canvas_store: zeroclaw_runtime::tools::CanvasStore::new(),
        #[cfg(feature = "webauthn")]
        webauthn: None,
        cancel_tokens: Arc::new(std::sync::Mutex::new(
            gateway::GatewayCancellationRegistry::default(),
        )),
        pending_reload: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        tui_registry: None,
        sop_engine: None,
        sop_audit: None,
        sop_driver_handles: None,
    }
}

fn run_cli_patch_output(config_dir: &std::path::Path, patch_doc: &[u8]) -> Output {
    let bin = env!("CARGO_BIN_EXE_zeroclaw");
    Command::new(bin)
        .env("ZEROCLAW_CONFIG_DIR", config_dir)
        .env("RUST_LOG", "off")
        .args(["config", "patch", "--json", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            {
                use std::io::Write;
                child
                    .stdin
                    .as_mut()
                    .expect("child stdin")
                    .write_all(patch_doc)?;
            }
            child.wait_with_output()
        })
        .expect("run zeroclaw config patch")
}

/// Run `zeroclaw config patch - ` **without** `--json`, exercising the
/// human-readable failure branch of `config_patch_fail_json_or_human`.
fn run_cli_patch_output_human(config_dir: &std::path::Path, patch_doc: &[u8]) -> Output {
    let bin = env!("CARGO_BIN_EXE_zeroclaw");
    Command::new(bin)
        .env("ZEROCLAW_CONFIG_DIR", config_dir)
        .env("RUST_LOG", "off")
        .args(["config", "patch", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            {
                use std::io::Write;
                child
                    .stdin
                    .as_mut()
                    .expect("child stdin")
                    .write_all(patch_doc)?;
            }
            child.wait_with_output()
        })
        .expect("run zeroclaw config patch (human mode)")
}

/// Drive a failing patch in human mode and return stderr. Asserts the
/// no-`--json` contract: nonzero exit, empty stdout, and stderr that is
/// human-readable text rather than a JSON error envelope.
fn run_cli_patch_human(config_dir: &std::path::Path, patch_doc: &[u8]) -> String {
    let output = run_cli_patch_output_human(config_dir, patch_doc);
    assert!(!output.status.success(), "patch should fail");
    assert!(
        output.stdout.is_empty(),
        "failed human-mode patch should not emit success stdout: {}",
        String::from_utf8_lossy(&output.stdout),
    );

    let stderr = String::from_utf8(output.stderr).expect("stderr utf8");
    assert!(
        serde_json::from_str::<serde_json::Value>(stderr.trim()).is_err(),
        "human-mode stderr must NOT be a JSON envelope: {stderr}"
    );
    stderr
}

fn run_cli_patch(config_dir: &std::path::Path, patch_doc: &[u8]) -> serde_json::Value {
    let output = run_cli_patch_output(config_dir, patch_doc);
    assert!(!output.status.success(), "patch should fail");
    assert!(
        output.stdout.is_empty(),
        "failed --json patch should not emit success stdout: {}",
        String::from_utf8_lossy(&output.stdout),
    );

    let stderr = String::from_utf8(output.stderr).expect("stderr utf8");
    serde_json::from_str(&stderr).expect("stderr should be JSON error envelope")
}

fn run_cli_patch_success(config_dir: &std::path::Path, patch_doc: &[u8]) -> serde_json::Value {
    let output = run_cli_patch_output(config_dir, patch_doc);
    assert!(output.status.success(), "patch should succeed");
    assert!(
        output.stderr.is_empty(),
        "successful --json patch should not emit stderr: {}",
        String::from_utf8_lossy(&output.stderr),
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout utf8");
    serde_json::from_str(&stdout).expect("stdout should be JSON success envelope")
}

fn seed_agent_repair_dependencies(config_dir: &std::path::Path) {
    std::fs::write(
        config_dir.join("config.toml"),
        format!(
            r#"
schema_version = {}

[providers.models.openai.primary]
api_key = "test-key"
model = "gpt-test"

[risk_profiles.standard]
level = "supervised"
"#,
            zeroclaw_config::migration::CURRENT_SCHEMA_VERSION
        ),
    )
    .expect("seed config");
}

fn assert_cli_set_completes_agent_in_order(first: (&str, &str), second: (&str, &str)) {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    seed_agent_repair_dependencies(config_dir.path());

    run_cli_set(config_dir.path(), first.0, first.1);
    run_cli_set(config_dir.path(), second.0, second.1);

    let raw = std::fs::read_to_string(config_dir.path().join("config.toml"))
        .expect("read completed config");
    let config: Config = toml::from_str(&raw).expect("parse completed config");
    config.validate().expect("completed agent must validate");
}

#[test]
fn config_set_completes_agent_provider_first() {
    assert_cli_set_completes_agent_in_order(
        ("agents.worker.model_provider", "openai.primary"),
        ("agents.worker.risk_profile", "standard"),
    );
}

#[test]
fn config_set_completes_agent_risk_profile_first() {
    assert_cli_set_completes_agent_in_order(
        ("agents.worker.risk_profile", "standard"),
        ("agents.worker.model_provider", "openai.primary"),
    );
}

#[cfg(feature = "gateway")]
async fn run_http_patch(config_dir: &std::path::Path, patch_doc: &[u8]) -> serde_json::Value {
    let config = Config {
        config_path: config_dir.join("config.toml"),
        ..Config::default()
    };
    config.save().await.expect("save initial config");

    let app = Router::new()
        .route("/api/config", patch(gateway::api_config::handle_patch))
        .with_state(test_state(config));
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .method(axum::http::Method::PATCH)
                .uri("/api/config")
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(patch_doc.to_vec()))
                .expect("request"),
        )
        .await
        .expect("http patch response");

    assert_eq!(response.status(), axum::http::StatusCode::NOT_FOUND);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read response body");
    serde_json::from_slice(&body).expect("http body should be JSON error envelope")
}

#[test]
fn config_patch_json_success_emits_envelope_and_persists_change() {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    let envelope = run_cli_patch_success(
        config_dir.path(),
        br#"[{"op":"replace","path":"/gateway/host","value":"127.0.0.2"}]"#,
    );

    assert_eq!(envelope["saved"], true);
    assert_eq!(envelope["results"][0]["op"], "replace");
    assert_eq!(envelope["results"][0]["path"], "gateway.host");
    assert_eq!(envelope["results"][0]["value"], "127.0.0.2");

    let saved =
        std::fs::read_to_string(config_dir.path().join("config.toml")).expect("read saved config");
    let parsed: Config = toml::from_str(&saved).expect("saved config should parse");
    assert_eq!(parsed.gateway.host, "127.0.0.2");
}

fn run_cli_set_output(config_dir: &std::path::Path, prop: &str, value: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_zeroclaw"))
        .env("ZEROCLAW_CONFIG_DIR", config_dir)
        .env("RUST_LOG", "off")
        .args(["config", "set", "--no-interactive", "--", prop, value])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run zeroclaw config set")
}

#[test]
fn config_set_and_patch_persist_a2a_peers() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    std::fs::write(
        &config_path,
        r#"schema_version = 4
[[a2a.client.peers]]
name = "existing"
base_url = "http://localhost:9000"
"#,
    )
    .unwrap();

    for (name, port) in [("existing", 9001), ("from_set", 9002)] {
        let output = run_cli_set_output(
            dir.path(),
            &format!("a2a.client.peers.{name}.base_url"),
            &format!("http://localhost:{port}"),
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    run_cli_patch_success(
        dir.path(),
        br#"[{"op":"add","path":"/a2a/client/peers/from_patch/base_url","value":"http://localhost:9003"}]"#,
    );

    let invalid = run_cli_set_output(dir.path(), "a2a.client.peers.typo.unknown_field", "value");
    assert!(!invalid.status.success());

    let saved: Config = toml::from_str(&std::fs::read_to_string(config_path).unwrap()).unwrap();
    let peers: Vec<_> = saved
        .a2a
        .client
        .peers
        .iter()
        .map(|peer| (peer.name.as_str(), peer.base_url.as_str()))
        .collect();
    assert_eq!(
        peers,
        [
            ("existing", "http://localhost:9001"),
            ("from_set", "http://localhost:9002"),
            ("from_patch", "http://localhost:9003"),
        ]
    );
}

fn saved_vector_weight(config_dir: &std::path::Path) -> f64 {
    let saved = std::fs::read_to_string(config_dir.join("config.toml")).expect("read saved config");
    let parsed: Config = toml::from_str(&saved).expect("saved config should parse");
    parsed.memory.vector_weight
}

/// `zeroclaw config set` and `zeroclaw config patch` refuse text that reads
/// as infinity or NaN for a float field: the command fails and the value in
/// the file stays. A finite value still stores.
#[test]
fn config_set_and_patch_refuse_non_finite_float_text() {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    run_cli_patch_success(
        config_dir.path(),
        br#"[{"op":"replace","path":"/memory/vector_weight","value":0.6}]"#,
    );
    assert_eq!(saved_vector_weight(config_dir.path()), 0.6);

    for text in [
        "inf", "+inf", "-inf", "Infinity", "infinity", "NaN", "nan", "1e999", "-1e999",
    ] {
        let output = run_cli_set_output(config_dir.path(), "memory.vector_weight", text);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "config set {text}: {stderr}");
        assert!(
            stderr.contains("Invalid float value"),
            "config set {text}: {stderr}"
        );
        assert_eq!(
            saved_vector_weight(config_dir.path()),
            0.6,
            "config set {text}"
        );

        let patch = serde_json::json!([
            {"op": "replace", "path": "/memory/vector_weight", "value": text}
        ]);
        let envelope = run_cli_patch(config_dir.path(), patch.to_string().as_bytes());
        assert_eq!(
            envelope["code"], "value_type_mismatch",
            "config patch {text}: {envelope}"
        );
        assert_eq!(
            envelope["path"], "memory.vector_weight",
            "config patch {text}: {envelope}"
        );
        assert_eq!(
            saved_vector_weight(config_dir.path()),
            0.6,
            "config patch {text}"
        );
    }

    let output = run_cli_set_output(config_dir.path(), "memory.vector_weight", "0.65");
    assert!(
        output.status.success(),
        "config set 0.65: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(saved_vector_weight(config_dir.path()), 0.65);
}

#[cfg(feature = "gateway")]
#[tokio::test]
async fn config_patch_json_failed_op_matches_http_error_envelope() {
    let patch_doc = br#"[{"op":"replace","path":"/not/a/path","value":"x"}]"#;
    let cli_config_dir = tempfile::tempdir().expect("temp cli config dir");
    let http_config_dir = tempfile::tempdir().expect("temp http config dir");

    let cli_envelope = run_cli_patch(cli_config_dir.path(), patch_doc);
    let http_envelope = run_http_patch(http_config_dir.path(), patch_doc).await;

    for field in ["code", "path", "op_index"] {
        assert_eq!(
            cli_envelope[field], http_envelope[field],
            "CLI and HTTP mismatch on `{field}`:\nCLI:  {cli_envelope}\nHTTP: {http_envelope}",
        );
    }
    assert_eq!(cli_envelope["code"], "path_not_found");
    assert_eq!(cli_envelope["path"], "not.a.path");
    assert_eq!(cli_envelope["op_index"], 0);
    assert!(
        cli_envelope["message"]
            .as_str()
            .expect("message")
            .contains("not.a.path"),
        "message should identify path: {cli_envelope}"
    );
    assert_eq!(cli_envelope["message"], http_envelope["message"]);
}

#[test]
fn config_patch_json_malformed_operation_emits_structured_error_envelope() {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    let envelope = run_cli_patch(
        config_dir.path(),
        br#"[{"path":"/gateway/host","value":"x"}]"#,
    );

    assert_eq!(envelope["code"], "value_type_mismatch");
    assert_eq!(envelope["op_index"], 0);
    assert!(envelope.get("path").is_none());
    assert!(
        envelope["message"]
            .as_str()
            .expect("message")
            .contains("requires string `op` field"),
        "message should describe malformed operation: {envelope}"
    );
}

#[test]
fn config_patch_json_post_apply_validation_emits_structured_error_envelope() {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    let envelope = run_cli_patch(
        config_dir.path(),
        br#"[{"op":"replace","path":"/gateway/host","value":""}]"#,
    );

    assert_eq!(envelope["code"], "required_field_empty");
    assert_eq!(envelope["path"], "gateway.host");
    assert!(envelope.get("op_index").is_none());
    assert!(
        envelope["message"]
            .as_str()
            .expect("message")
            .contains("gateway.host must not be empty"),
        "message should describe validation failure: {envelope}"
    );
}

/// Review follow-up: an out-of-range pairing-code length must be
/// refused at the write, not clamped later at mint time. `config patch`
/// runs `Config::validate()` post-apply and before `save_dirty()`, so the
/// weak value never reaches disk.
#[test]
fn config_patch_rejects_a_pairing_code_length_below_the_minimum() {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    let envelope = run_cli_patch(
        config_dir.path(),
        br#"[{"op":"replace","path":"/gateway/pairing_code/length","value":5}]"#,
    );

    assert_eq!(envelope["code"], "invalid_numeric_range", "{envelope}");
    assert_eq!(
        envelope["path"], "gateway.pairing_code.length",
        "{envelope}"
    );
    assert!(
        envelope["message"]
            .as_str()
            .expect("message")
            .contains("out of range"),
        "message should describe the range violation: {envelope}"
    );

    // Nothing was written: the file is either absent or still at the default.
    let written =
        std::fs::read_to_string(config_dir.path().join("config.toml")).unwrap_or_default();
    assert!(
        !written.contains("length = 5"),
        "a rejected patch must not persist the weak length: {written}"
    );
}

#[test]
fn config_patch_rejects_a_pairing_code_length_above_the_maximum() {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    let envelope = run_cli_patch(
        config_dir.path(),
        br#"[{"op":"replace","path":"/gateway/pairing_code/length","value":129}]"#,
    );

    assert_eq!(envelope["code"], "invalid_numeric_range", "{envelope}");
    assert_eq!(
        envelope["path"], "gateway.pairing_code.length",
        "{envelope}"
    );
}

/// The companion positive case: an in-range strengthening is accepted and
/// persisted, so the rejection above is not just "everything fails".
#[test]
fn config_patch_accepts_an_in_range_pairing_code_policy() {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    let output = run_cli_patch_output(
        config_dir.path(),
        br#"[{"op":"replace","path":"/gateway/pairing_code/length","value":24},
             {"op":"replace","path":"/gateway/pairing_code/charset","value":"unambiguous"}]"#,
    );
    assert!(
        output.status.success(),
        "in-range patch must succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let written =
        std::fs::read_to_string(config_dir.path().join("config.toml")).expect("config written");
    assert!(written.contains("length = 24"), "{written}");
    assert!(written.contains("charset = \"unambiguous\""), "{written}");
}

#[test]
fn config_patch_json_missing_value_field_emits_structured_error_envelope() {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    let envelope = run_cli_patch(
        config_dir.path(),
        br#"[{"op":"add","path":"/gateway/host"}]"#,
    );

    assert_eq!(envelope["code"], "value_type_mismatch");
    assert_eq!(envelope["path"], "gateway.host");
    assert_eq!(envelope["op_index"], 0);
    assert!(
        envelope["message"]
            .as_str()
            .expect("message")
            .contains("missing `value` field"),
        "message should describe the missing `value` field: {envelope}"
    );
}

/// The rejection is recorded just before the process exits with status 1. It
/// has to be in the trace log afterwards: the exit waits for the log writer
/// instead of ending with the event still queued for it.
#[test]
fn config_patch_json_rejection_is_in_the_trace_log_after_the_exit() {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    let out = Command::new(env!("CARGO_BIN_EXE_zeroclaw"))
        .env("ZEROCLAW_CONFIG_DIR", config_dir.path())
        .env_remove("RUST_LOG")
        .args(["config", "patch", "--json", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            {
                use std::io::Write;
                child
                    .stdin
                    .as_mut()
                    .expect("child stdin")
                    .write_all(br#"[{"op":"add","path":"/gateway/host"}]"#)?;
            }
            child.wait_with_output()
        })
        .expect("run zeroclaw config patch");
    assert_eq!(out.status.code(), Some(1), "the patch should be rejected");

    let log = config_dir.path().join("data/state/runtime-trace.jsonl");
    let text = std::fs::read_to_string(&log)
        .unwrap_or_else(|err| panic!("no trace log at {}: {err}", log.display()));
    let rows: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).expect("every trace row is one JSON object"))
        .collect();
    assert!(
        rows.iter().any(|row| {
            row["message"] == "config patch op rejected: missing `value` field"
                && row["attributes"]["op_index"] == 0
        }),
        "the rejection is not in the trace log:\n{text}"
    );
}

/// A config whose trace log cannot be written: a directory sits where the
/// file should be. `verifiable_intent` is enabled so that start-up records an
/// event, which then fails to write and gives the exit something to report.
fn config_dir_with_unwritable_trace_log() -> tempfile::TempDir {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    let blocked_log = config_dir.path().join("blocked-runtime-log");
    std::fs::create_dir(&blocked_log).expect("occupy the log destination with a directory");
    let log_path = toml::Value::String(blocked_log.to_string_lossy().into_owned());
    std::fs::write(
        config_dir.path().join("config.toml"),
        format!(
            "schema_version = 4\n\n[observability]\nlog_persistence = \"rolling\"\n\
             log_persistence_path = {log_path}\n\n[verifiable_intent]\nenabled = true\n"
        ),
    )
    .expect("write config.toml");
    config_dir
}

/// Run `zeroclaw config <args>` with `patch_doc` on stdin. `RUST_LOG=warn`,
/// unlike the `off` the other helpers here use, lets the start-up warning be
/// recorded, so that there is a write to fail.
fn run_config_with_warnings_recorded(
    config_dir: &std::path::Path,
    args: &[&str],
    patch_doc: &[u8],
) -> Output {
    Command::new(env!("CARGO_BIN_EXE_zeroclaw"))
        .env("ZEROCLAW_CONFIG_DIR", config_dir)
        .env("RUST_LOG", "warn")
        .arg("config")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            {
                use std::io::Write;
                child
                    .stdin
                    .as_mut()
                    .expect("child stdin")
                    .write_all(patch_doc)?;
            }
            child.wait_with_output()
        })
        .expect("run zeroclaw config")
}

/// With `--json` the caller reads stderr as one JSON document. A trace log
/// that could not be written must not add a warning line to it.
#[test]
fn config_patch_json_rejection_stays_one_json_document_when_the_trace_log_is_unwritable() {
    let config_dir = config_dir_with_unwritable_trace_log();
    let out = run_config_with_warnings_recorded(
        config_dir.path(),
        &["patch", "--json", "-"],
        br#"[{"op":"add","path":"/gateway/host"}]"#,
    );
    assert_eq!(out.status.code(), Some(1), "the patch should be rejected");
    let stderr = String::from_utf8(out.stderr).expect("stderr is UTF-8");
    let envelope: serde_json::Value = serde_json::from_str(&stderr)
        .unwrap_or_else(|err| panic!("stderr is not one JSON document ({err}):\n{stderr}"));
    assert_eq!(envelope["op_index"], 0, "{envelope}");
}

/// The same for `config get --json` on a property that does not exist.
#[test]
fn config_get_json_error_stays_one_json_document_when_the_trace_log_is_unwritable() {
    let config_dir = config_dir_with_unwritable_trace_log();
    let out = run_config_with_warnings_recorded(
        config_dir.path(),
        &["get", "no.such.property", "--json"],
        b"",
    );
    assert_eq!(out.status.code(), Some(1), "the property does not exist");
    let stderr = String::from_utf8(out.stderr).expect("stderr is UTF-8");
    let envelope: serde_json::Value = serde_json::from_str(&stderr)
        .unwrap_or_else(|err| panic!("stderr is not one JSON document ({err}):\n{stderr}"));
    assert_eq!(envelope["path"], "no.such.property", "{envelope}");
}

/// Without `--json` the same failure is said on stderr, with its cause.
#[test]
fn an_unwritable_trace_log_is_reported_when_the_command_exits() {
    let config_dir = config_dir_with_unwritable_trace_log();
    let out = run_config_with_warnings_recorded(
        config_dir.path(),
        &["patch", "-"],
        br#"[{"op":"add","path":"/gateway/host"}]"#,
    );
    assert_eq!(out.status.code(), Some(1), "the patch should be rejected");
    let stderr = String::from_utf8(out.stderr).expect("stderr is UTF-8");
    assert!(
        stderr.contains("warning: the trace log may be missing events:")
            && stderr.contains("opening log file")
            && stderr.contains("blocked-runtime-log"),
        "the exit did not say the trace log could not be written:\n{stderr}"
    );
}

#[test]
fn config_patch_json_value_coercion_failure_emits_structured_error_envelope() {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    // `enabled` is a bool field; a JSON array is the wrong shape and must be
    // rejected by `coerce_for_set_prop` before ever reaching `set_prop`.
    let envelope = run_cli_patch(
        config_dir.path(),
        br#"[{"op":"add","path":"/channels/telegram/coercebot/enabled","value":["not","a","bool"]}]"#,
    );

    assert_eq!(envelope["code"], "value_type_mismatch");
    assert_eq!(envelope["path"], "channels.telegram.coercebot.enabled");
    assert_eq!(envelope["op_index"], 0);
    assert!(
        envelope["message"]
            .as_str()
            .expect("message")
            .contains("bool field requires"),
        "message should describe the bool coercion failure: {envelope}"
    );

    let saved =
        std::fs::read_to_string(config_dir.path().join("config.toml")).expect("read saved config");
    let cfg: Config = toml::from_str(&saved).expect("saved config should parse");
    assert!(
        !cfg.channels.telegram.contains_key("coercebot"),
        "a coercion failure must not leave a phantom alias on disk: {saved}"
    );
}

#[test]
fn config_patch_human_missing_value_field_emits_readable_error_without_json_envelope() {
    // Mirrors `config_patch_json_missing_value_field_emits_structured_error_envelope`
    // but on the no-`--json` branch: the compatibility half of the
    // machine-readable/human-readable output contract.
    let config_dir = tempfile::tempdir().expect("temp config dir");
    let stderr = run_cli_patch_human(
        config_dir.path(),
        br#"[{"op":"add","path":"/gateway/host"}]"#,
    );

    assert!(
        stderr.contains("op[0]")
            && stderr.contains("gateway.host")
            && stderr.contains("missing `value` field"),
        "human stderr should describe the missing `value` field: {stderr}"
    );
    // The structured field names must NOT leak into human output.
    assert!(
        !stderr.contains("\"code\"") && !stderr.contains("value_type_mismatch"),
        "human stderr must not contain JSON envelope fields: {stderr}"
    );
}

#[test]
fn config_patch_human_value_coercion_failure_emits_readable_error_without_json_envelope() {
    // Mirrors `config_patch_json_value_coercion_failure_emits_structured_error_envelope`
    // on the no-`--json` branch, and re-asserts the no-phantom-alias guarantee.
    let config_dir = tempfile::tempdir().expect("temp config dir");
    let stderr = run_cli_patch_human(
        config_dir.path(),
        br#"[{"op":"add","path":"/channels/telegram/coercebot/enabled","value":["not","a","bool"]}]"#,
    );

    assert!(
        stderr.contains("bool field requires"),
        "human stderr should describe the bool coercion failure: {stderr}"
    );
    assert!(
        !stderr.contains("\"code\"") && !stderr.contains("\"op_index\""),
        "human stderr must not contain JSON envelope fields: {stderr}"
    );

    let saved =
        std::fs::read_to_string(config_dir.path().join("config.toml")).expect("read saved config");
    let cfg: Config = toml::from_str(&saved).expect("saved config should parse");
    assert!(
        !cfg.channels.telegram.contains_key("coercebot"),
        "a coercion failure must not leave a phantom alias on disk: {saved}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Alias auto-materialization (mirrors `PATCH /api/config`'s
// `ensure_map_key_for_path` guard in `handle_patch`, api_config.rs:2040-2051)
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn config_patch_add_materializes_new_map_alias_and_persists() {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    let envelope = run_cli_patch_success(
        config_dir.path(),
        br#"[
            {"op":"add","path":"/channels/telegram/newbot/enabled","value":true},
            {"op":"add","path":"/channels/telegram/newbot/bot_token","value":"dummy-token"}
        ]"#,
    );

    assert_eq!(envelope["saved"], true);
    assert_eq!(envelope["results"][0]["op"], "add");
    assert_eq!(
        envelope["results"][0]["path"],
        "channels.telegram.newbot.enabled"
    );
    assert_eq!(envelope["results"][0]["value"], "true");

    let saved =
        std::fs::read_to_string(config_dir.path().join("config.toml")).expect("read saved config");
    let parsed: Config = toml::from_str(&saved).expect("saved config should parse");
    let newbot = parsed
        .channels
        .telegram
        .get("newbot")
        .expect("new alias should be persisted to disk");
    assert!(
        newbot.enabled,
        "materialized alias should carry the patched value"
    );
}

/// A patch that creates an agent while the configured store is empty and then
/// points `knowledge.db_path` at a store holding that alias's retained rows is
/// refused on the creating op before anything is saved.
#[test]
fn config_patch_refuses_to_move_the_store_onto_a_new_agents_retained_knowledge() {
    use zeroclaw_memory::knowledge_graph::{KnowledgeGraph, KnowledgeScope, NodeType};

    let config_dir = tempfile::tempdir().expect("temp config dir");
    let retained = config_dir.path().join("retained.db");
    KnowledgeGraph::new(&retained, 100)
        .expect("seed knowledge store")
        .add_node(
            &KnowledgeScope::for_agent("retired", Vec::<String>::new()),
            NodeType::Pattern,
            "retained",
            "retired agent knowledge",
            &[],
            None,
        )
        .expect("seed a retired agent's row");
    let create = serde_json::json!({"op": "add", "path": "/agents/retired/enabled", "value": true});
    let move_store = serde_json::json!({
        "op": "replace",
        "path": "/knowledge/db_path",
        "value": retained.to_string_lossy(),
    });
    let persisted = |dir: &std::path::Path| -> bool {
        std::fs::read_to_string(dir.join("config.toml"))
            .ok()
            .and_then(|saved| toml::from_str::<Config>(&saved).ok())
            .is_some_and(|parsed| parsed.agents.contains_key("retired"))
    };

    // Either order is refused on the creating op, in the per-op refusal's shape.
    for (ops, creating_op) in [
        (serde_json::json!([create, move_store]), 0),
        (serde_json::json!([move_store, create]), 1),
    ] {
        let patch = serde_json::to_vec(&ops).expect("serialize patch");
        let envelope = run_cli_patch(config_dir.path(), &patch);
        assert_eq!(envelope["code"], "validation_failed", "{envelope}");
        assert_eq!(envelope["path"], "agents.retired.enabled");
        assert_eq!(envelope["op_index"], creating_op);
        assert!(
            envelope["message"]
                .as_str()
                .is_some_and(|message| message.contains("still owns knowledge")),
            "{envelope}"
        );
        assert!(
            !persisted(config_dir.path()),
            "a refused patch must not persist"
        );

        let human = run_cli_patch_human(config_dir.path(), &patch);
        assert!(
            human.contains(&format!(
                "op[{creating_op}] `add` on `agents.retired.enabled`"
            )),
            "the human error must name the creating op and path: {human}"
        );
        assert!(!persisted(config_dir.path()));
    }
}

/// `config patch` resolves the default knowledge store under the config
/// directory. An agent alias whose retired knowledge is still there must not
/// be recreated by a patch until that knowledge is purged.
#[test]
fn config_patch_refuses_to_recreate_agent_with_retained_knowledge() {
    use zeroclaw_memory::knowledge_graph::{KnowledgeGraph, KnowledgeScope, NodeType};

    let config_dir = tempfile::tempdir().expect("temp config dir");
    let graph_path = config_dir.path().join("knowledge.db");
    let graph = KnowledgeGraph::new(&graph_path, 100).expect("seed knowledge store");
    graph
        .add_node(
            &KnowledgeScope::for_agent("retired", Vec::<String>::new()),
            NodeType::Pattern,
            "retained",
            "retired agent knowledge",
            &[],
            None,
        )
        .expect("seed a retired agent's row");
    drop(graph);
    let patch = br#"[{"op":"add","path":"/agents/retired/enabled","value":true}]"#;
    let persisted = |dir: &std::path::Path| -> bool {
        std::fs::read_to_string(dir.join("config.toml"))
            .ok()
            .and_then(|saved| toml::from_str::<Config>(&saved).ok())
            .is_some_and(|parsed| parsed.agents.contains_key("retired"))
    };

    let envelope = run_cli_patch(config_dir.path(), patch);
    assert_eq!(envelope["code"], "validation_failed", "{envelope}");
    assert_eq!(envelope["path"], "agents.retired.enabled");
    assert_eq!(envelope["op_index"], 0);
    assert!(
        envelope["message"]
            .as_str()
            .is_some_and(|message| message.contains("still owns knowledge")),
        "{envelope}"
    );
    assert!(
        !persisted(config_dir.path()),
        "a refused patch must not persist"
    );

    let human = run_cli_patch_human(config_dir.path(), patch);
    assert!(
        human.contains("op[0]") && human.contains("agents.retired.enabled"),
        "the human error must name the op and path: {human}"
    );
    assert!(!persisted(config_dir.path()));

    let graph = KnowledgeGraph::new(&graph_path, 100).expect("reopen knowledge store");
    let snapshot = graph.export_owner("retired").expect("export retired rows");
    graph
        .purge_archived_owner("retired", &snapshot)
        .expect("converge the retirement");
    drop(graph);
    // A complete agent saves once the retirement has converged; the offline
    // save validates the provider and profile references a new agent needs.
    let recreate = br#"[
        {"op":"add","path":"/providers/models/anthropic/default/model","value":"claude-sonnet-4-5"},
        {"op":"add","path":"/risk_profiles/standard/workspace_only","value":true},
        {"op":"add","path":"/runtime_profiles/standard/agentic","value":true},
        {"op":"add","path":"/agents/retired/model_provider","value":"anthropic.default"},
        {"op":"add","path":"/agents/retired/risk_profile","value":"standard"},
        {"op":"add","path":"/agents/retired/runtime_profile","value":"standard"},
        {"op":"add","path":"/agents/retired/enabled","value":true}
    ]"#;
    let output = run_cli_patch_output(config_dir.path(), recreate);
    assert!(
        output.status.success(),
        "recreation must succeed after cleanup: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        persisted(config_dir.path()),
        "recreation succeeds after cleanup"
    );
}

#[test]
fn config_patch_replace_materializes_new_map_alias_and_persists() {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    let envelope = run_cli_patch_success(
        config_dir.path(),
        br#"[
            {"op":"replace","path":"/channels/telegram/anotherbot/enabled","value":true},
            {"op":"replace","path":"/channels/telegram/anotherbot/bot_token","value":"dummy-token"}
        ]"#,
    );

    assert_eq!(envelope["saved"], true);
    assert_eq!(envelope["results"][0]["op"], "replace");
    assert_eq!(
        envelope["results"][0]["path"],
        "channels.telegram.anotherbot.enabled"
    );

    let saved =
        std::fs::read_to_string(config_dir.path().join("config.toml")).expect("read saved config");
    let parsed: Config = toml::from_str(&saved).expect("saved config should parse");
    let bot = parsed
        .channels
        .telegram
        .get("anotherbot")
        .expect("new alias should be persisted to disk via `replace` too");
    assert!(bot.enabled);
}

#[test]
fn config_patch_replace_on_existing_alias_does_not_recreate_it() {
    let config_dir = tempfile::tempdir().expect("temp config dir");

    // Establish the alias first.
    run_cli_patch_success(
        config_dir.path(),
        br#"[
            {"op":"add","path":"/channels/telegram/existingbot/enabled","value":true},
            {"op":"add","path":"/channels/telegram/existingbot/bot_token","value":"dummy-token"}
        ]"#,
    );
    let saved_before = std::fs::read_to_string(config_dir.path().join("config.toml"))
        .expect("read config after setup");
    let before: Config = toml::from_str(&saved_before).expect("config should parse");
    let mut keys_before = before
        .get_map_keys("channels.telegram")
        .expect("channels.telegram should be a map-keyed section");
    keys_before.sort();

    let envelope = run_cli_patch_success(
        config_dir.path(),
        br#"[{"op":"replace","path":"/channels/telegram/existingbot/enabled","value":false}]"#,
    );
    assert_eq!(envelope["results"][0]["value"], "false");

    let saved_after = std::fs::read_to_string(config_dir.path().join("config.toml"))
        .expect("read config after replace");
    let after: Config = toml::from_str(&saved_after).expect("config should parse");
    let mut keys_after = after
        .get_map_keys("channels.telegram")
        .expect("channels.telegram should be a map-keyed section");
    keys_after.sort();

    assert_eq!(
        keys_before, keys_after,
        "replace on an existing alias must not add or remove aliases"
    );
    assert!(!after.channels.telegram["existingbot"].enabled);
}

#[test]
fn config_patch_remove_and_test_do_not_materialize_unknown_alias() {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    // Establish a config.toml on disk first via a benign, unrelated op.
    run_cli_patch_success(
        config_dir.path(),
        br#"[{"op":"replace","path":"/gateway/host","value":"127.0.0.4"}]"#,
    );

    let remove_envelope = run_cli_patch(
        config_dir.path(),
        br#"[{"op":"remove","path":"/channels/telegram/ghostbot/enabled"}]"#,
    );
    assert_eq!(remove_envelope["code"], "path_not_found");
    assert_eq!(
        remove_envelope["path"],
        "channels.telegram.ghostbot.enabled"
    );

    let test_envelope = run_cli_patch(
        config_dir.path(),
        br#"[{"op":"test","path":"/channels/telegram/ghostbot/enabled","value":true}]"#,
    );
    assert_eq!(test_envelope["code"], "path_not_found");
    assert_eq!(test_envelope["path"], "channels.telegram.ghostbot.enabled");

    let saved =
        std::fs::read_to_string(config_dir.path().join("config.toml")).expect("read saved config");
    let cfg: Config = toml::from_str(&saved).expect("saved config should parse");
    assert!(
        !cfg.channels.telegram.contains_key("ghostbot"),
        "remove/test must not materialize an unknown alias: {saved}"
    );
}

#[test]
fn config_patch_add_on_reserved_default_agent_is_refused() {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    // Establish a config.toml on disk first via a benign, unrelated op.
    run_cli_patch_success(
        config_dir.path(),
        br#"[{"op":"replace","path":"/gateway/host","value":"127.0.0.5"}]"#,
    );

    let envelope = run_cli_patch(
        config_dir.path(),
        br#"[{"op":"add","path":"/agents/default/enabled","value":true}]"#,
    );

    assert_eq!(envelope["code"], "validation_failed");
    assert_eq!(envelope["path"], "agents.default.enabled");
    assert_eq!(envelope["op_index"], 0);
    assert!(
        envelope["message"]
            .as_str()
            .expect("message")
            .contains("alias `default` is reserved"),
        "message should name the reserved alias: {envelope}"
    );

    let saved =
        std::fs::read_to_string(config_dir.path().join("config.toml")).expect("read saved config");
    let cfg: Config = toml::from_str(&saved).expect("saved config should parse");
    assert!(
        !cfg.agents.contains_key("default"),
        "reserved alias must not be materialized"
    );
}

#[test]
fn config_patch_add_failure_after_materialization_does_not_persist_phantom_alias() {
    let config_dir = tempfile::tempdir().expect("temp config dir");

    let envelope = run_cli_patch(
        config_dir.path(),
        br#"[{"op":"add","path":"/channels/telegram/phantombot/reply_min_interval_secs","value":99999}]"#,
    );
    assert_eq!(envelope["code"], "invalid_numeric_range");
    assert_eq!(
        envelope["path"],
        "channels.telegram.phantombot.reply_min_interval_secs"
    );

    let saved =
        std::fs::read_to_string(config_dir.path().join("config.toml")).expect("read saved config");
    let cfg: Config = toml::from_str(&saved).expect("saved config should parse");
    assert!(
        !cfg.channels.telegram.contains_key("phantombot"),
        "a failed op must not leave a phantom alias on disk: {saved}"
    );
}

#[test]
fn config_patch_add_does_not_materialize_resource_keyed_rate_alias() {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    // Establish a config.toml on disk first via a benign, unrelated op.
    run_cli_patch_success(
        config_dir.path(),
        br#"[{"op":"replace","path":"/gateway/host","value":"127.0.0.6"}]"#,
    );

    let envelope = run_cli_patch(
        config_dir.path(),
        br#"[{"op":"add","path":"/cost/rates/providers/models/openai/gpt-5/input_per_mtok","value":1.5}]"#,
    );
    assert_eq!(envelope["code"], "path_not_found");
    assert_eq!(
        envelope["path"],
        "cost.rates.providers.models.openai.gpt-5.input_per_mtok"
    );

    let saved =
        std::fs::read_to_string(config_dir.path().join("config.toml")).expect("read saved config");
    let cfg: Config = toml::from_str(&saved).expect("saved config should parse");
    assert!(
        cfg.cost.rates.providers.models.openai.is_empty(),
        "a leaf write must not auto-create a resource-keyed rate row: {saved}"
    );
}

/// Guard against future divergence, not regression coverage: this passes
/// identically before the `resource_key` exclusion, because `apply_dirty_path`
/// splits the dirty path on every dot and so a phantom `gpt-4` never reaches
/// disk. The dot-free `gpt-5` case above is the CLI's real signal.
#[test]
fn config_patch_replace_on_dotted_resource_id_does_not_plant_phantom_sibling() {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    let version = zeroclaw_config::migration::CURRENT_SCHEMA_VERSION;
    std::fs::write(
        config_dir.path().join("config.toml"),
        format!(
            "schema_version = {version}\n\n\
             [cost.rates.providers.models.openai.\"gpt-4.1\"]\n\
             input_per_mtok = 1.0\n"
        ),
    )
    .expect("seed config.toml");

    let envelope = run_cli_patch_success(
        config_dir.path(),
        br#"[{"op":"replace","path":"/cost/rates/providers/models/openai/gpt-4.1/input_per_mtok","value":2.5}]"#,
    );
    assert_eq!(envelope["saved"], true);

    let saved =
        std::fs::read_to_string(config_dir.path().join("config.toml")).expect("read saved config");
    let cfg: Config = toml::from_str(&saved).expect("saved config should parse");
    let keys: Vec<&String> = cfg.cost.rates.providers.models.openai.keys().collect();
    assert_eq!(
        keys,
        vec!["gpt-4.1"],
        "no phantom `gpt-4` sibling may appear: {saved}"
    );
}

fn run_cli_init(config_dir: &std::path::Path, section: &str) -> serde_json::Value {
    let bin = env!("CARGO_BIN_EXE_zeroclaw");
    let output = Command::new(bin)
        .env("ZEROCLAW_CONFIG_DIR", config_dir)
        .env("RUST_LOG", "off")
        .args(["config", "init", section, "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run zeroclaw config init");
    assert!(
        output.status.success(),
        "config init should succeed: {}",
        String::from_utf8_lossy(&output.stderr),
    );
    let stdout = String::from_utf8(output.stdout).expect("stdout utf8");
    serde_json::from_str(&stdout).expect("stdout should be JSON envelope")
}

fn run_cli_get(config_dir: &std::path::Path, path: &str) -> serde_json::Value {
    let bin = env!("CARGO_BIN_EXE_zeroclaw");
    let output = Command::new(bin)
        .env("ZEROCLAW_CONFIG_DIR", config_dir)
        .env("RUST_LOG", "off")
        .args(["config", "get", path, "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run zeroclaw config get");
    assert!(
        output.status.success(),
        "config get should succeed after reloading the saved file: {}",
        String::from_utf8_lossy(&output.stderr),
    );
    let stdout = String::from_utf8(output.stdout).expect("stdout utf8");
    serde_json::from_str(&stdout).expect("stdout should be JSON envelope")
}

/// Run one non-interactive property write in a fresh CLI process.
fn run_cli_set(config_dir: &std::path::Path, path: &str, value: &str) {
    let bin = env!("CARGO_BIN_EXE_zeroclaw");
    let output = Command::new(bin)
        .env("ZEROCLAW_CONFIG_DIR", config_dir)
        .env("RUST_LOG", "off")
        .args(["config", "set", "--no-interactive", path, value])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run zeroclaw config set");
    assert!(
        output.status.success(),
        "config set {path} should succeed in a new process: {}",
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn required_field_sections_can_be_completed_across_cli_processes() {
    let cases: &[(&str, &[(&str, &str)])] = &[
        (
            "gateway.tls",
            &[
                ("gateway.tls.cert_path", "/tmp/zeroclaw-test-cert.pem"),
                ("gateway.tls.key_path", "/tmp/zeroclaw-test-key.pem"),
            ],
        ),
        (
            "transcription.local_whisper",
            &[(
                "transcription.local_whisper.url",
                "http://127.0.0.1:8080/v1/transcribe",
            )],
        ),
        (
            "tunnel.openvpn",
            &[("tunnel.openvpn.config_file", "/tmp/zeroclaw-test.ovpn")],
        ),
    ];

    for (section, writes) in cases {
        let config_dir = tempfile::tempdir().expect("temp config dir");
        let initialized = run_cli_init(config_dir.path(), section);
        assert!(
            initialized["initialized"]
                .as_array()
                .expect("initialized should be an array")
                .iter()
                .any(|value| value == section),
            "explicit init must include `{section}`: {initialized}",
        );

        // Each helper invocation launches a new process. Intermediate files may
        // still be incomplete, so every later write must repair from the
        // original TOML instead of relying on the resilient in-memory section.
        for (path, value) in *writes {
            run_cli_set(config_dir.path(), path, value);
        }

        let saved = std::fs::read_to_string(config_dir.path().join("config.toml"))
            .expect("read completed config");
        let strict: Config = toml::from_str(&saved).unwrap_or_else(|error| {
            panic!("completed `{section}` must strictly reload: {error}\n{saved}")
        });
        for (path, value) in *writes {
            assert_eq!(
                strict
                    .get_prop(path)
                    .expect("completed property should exist"),
                *value,
                "completed `{section}` property `{path}` must survive strict reload",
            );
        }
    }
}

#[test]
fn config_init_materializes_new_map_alias_and_persists() {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    // Seed a config.toml first: `save_dirty()` short-circuits to a full `save()`
    // when the file is missing, which would exercise the fallback instead of the
    // incremental dirty-path write this test exists to prove.
    run_cli_patch_success(
        config_dir.path(),
        br#"[{"op":"replace","path":"/gateway/host","value":"127.0.0.7"}]"#,
    );

    let envelope = run_cli_init(config_dir.path(), "risk_profiles.strict");
    assert_eq!(
        envelope["initialized"],
        serde_json::json!(["risk_profiles.strict"])
    );

    let saved =
        std::fs::read_to_string(config_dir.path().join("config.toml")).expect("read saved config");
    let cfg: Config = toml::from_str(&saved).expect("saved config should parse");
    assert!(
        cfg.risk_profiles.contains_key("strict"),
        "the new alias must survive save_dirty + reload: {saved}"
    );
}

#[test]
fn config_init_channel_alias_survives_config_reload() {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    run_cli_patch_success(
        config_dir.path(),
        br#"[{"op":"replace","path":"/gateway/host","value":"127.0.0.7"}]"#,
    );

    let envelope = run_cli_init(config_dir.path(), "channels.telegram.main");
    assert_eq!(
        envelope["initialized"],
        serde_json::json!(["channels.telegram.main"])
    );

    let reloaded = run_cli_get(config_dir.path(), "channels.telegram.main.enabled");
    assert_eq!(
        reloaded,
        serde_json::json!({
            "path": "channels.telegram.main.enabled",
            "value": "false",
        }),
        "the initialized channel alias must remain addressable after Config reload",
    );
}

#[cfg(feature = "agent-runtime")]
#[test]
fn agent_targeting_config_commands_fail_closed_while_daemon_owns_config() {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    run_cli_patch_success(
        config_dir.path(),
        br#"[{"op":"replace","path":"/gateway/host","value":"127.0.0.7"}]"#,
    );
    let data_dir = config_dir.path().join("data");
    std::fs::create_dir_all(&data_dir).expect("create resolved config data directory");
    let _owner = zeroclaw_runtime::live_config_authority::ConfigOwnershipGuard::acquire(&data_dir)
        .expect("hold daemon config ownership");
    let bin = env!("CARGO_BIN_EXE_zeroclaw");

    let commands: &[(&[&str], Option<&[u8]>)] = &[
        (
            &[
                "config",
                "set",
                "--no-interactive",
                "agents.recreated.enabled",
                "true",
            ],
            None,
        ),
        (&["config", "init", "agents.recreated", "--json"], None),
        (
            &["config", "patch", "--json", "-"],
            Some(br#"[{"op":"add","path":"/agents/recreated/enabled","value":true}]"#),
        ),
    ];

    for (args, stdin) in commands {
        let mut child = Command::new(bin)
            .env("ZEROCLAW_CONFIG_DIR", config_dir.path())
            .env("RUST_LOG", "off")
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn agent-targeting config command");
        if let Some(stdin) = stdin {
            use std::io::Write;
            child
                .stdin
                .as_mut()
                .expect("child stdin")
                .write_all(stdin)
                .expect("write patch body");
        }
        let output = child.wait_with_output().expect("wait for config command");
        assert!(
            !output.status.success(),
            "agent-targeting command must fail closed while config is owned: {:?}",
            args
        );
    }

    let saved = std::fs::read_to_string(config_dir.path().join("config.toml"))
        .expect("read config after refused commands");
    let config: Config = toml::from_str(&saved).expect("config should remain valid");
    assert!(!config.agents.contains_key("recreated"));
}

#[cfg(feature = "agent-runtime")]
#[test]
fn standalone_agent_ownership_uses_resolved_temp_data_dir_and_preserves_alias_validation() {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    let resolved_data_dir = config_dir.path().join("data");
    std::fs::create_dir_all(&resolved_data_dir).expect("create resolved data directory");
    run_cli_patch_success(
        config_dir.path(),
        br#"[{"op":"replace","path":"/gateway/host","value":"127.0.0.8"}]"#,
    );

    let run_agent = || {
        Command::new(env!("CARGO_BIN_EXE_zeroclaw"))
            .env("ZEROCLAW_CONFIG_DIR", config_dir.path())
            .env_remove("ZEROCLAW_DATA_DIR")
            .env_remove("ZEROCLAW_WORKSPACE")
            .env("RUST_LOG", "off")
            .args(["agent", "--agent", "missing", "--message", "should-not-run"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run zeroclaw agent")
    };

    let owner =
        zeroclaw_runtime::live_config_authority::ConfigOwnershipGuard::acquire(&resolved_data_dir)
            .expect("hold the actual ZEROCLAW_CONFIG_DIR-resolved data directory");
    let refused = run_agent();
    assert!(!refused.status.success());
    let refused_stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        refused_stderr.contains("Cannot run `zeroclaw agent` while another ZeroClaw process owns"),
        "ownership refusal must be actionable: {refused_stderr}"
    );
    assert!(
        !refused_stderr.contains("is not configured"),
        "ownership refusal must happen before alias validation or target construction: {refused_stderr}"
    );
    drop(owner);

    let validated = run_agent();
    assert!(!validated.status.success());
    let validated_stderr = String::from_utf8_lossy(&validated.stderr);
    assert!(
        validated_stderr.contains("`zeroclaw agent --agent missing` is not configured"),
        "after ownership release, the normal alias validation must run: {validated_stderr}"
    );
    assert!(
        !validated_stderr.contains("while another ZeroClaw process owns"),
        "released ownership must not leave a stale refusal: {validated_stderr}"
    );
}

#[cfg(all(feature = "agent-runtime", feature = "channel-acp-server"))]
#[test]
fn standalone_acp_ownership_refuses_before_store_open_and_retains_stdio_authority() {
    use zeroclaw::channels::acp_server::{AcpServer, AcpServerConfig};
    use zeroclaw_runtime::LiveConfigAuthority;
    use zeroclaw_runtime::live_config_authority::{ConfigOwnershipError, ConfigOwnershipGuard};

    let config_dir = tempfile::tempdir().expect("temp config dir");
    let resolved_data_dir = config_dir.path().join("data");
    std::fs::create_dir_all(&resolved_data_dir).expect("create resolved data directory");
    run_cli_patch_success(
        config_dir.path(),
        br#"[{"op":"replace","path":"/gateway/host","value":"127.0.0.8"}]"#,
    );
    let store_path = resolved_data_dir.join("sessions/acp-sessions.db");
    assert!(!store_path.exists());
    let run_acp = || {
        Command::new(env!("CARGO_BIN_EXE_zeroclaw"))
            .env("ZEROCLAW_CONFIG_DIR", config_dir.path())
            .env_remove("ZEROCLAW_DATA_DIR")
            .env_remove("ZEROCLAW_WORKSPACE")
            .env("RUST_LOG", "off")
            .arg("acp")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run zeroclaw acp with closed stdin")
    };

    let owner = ConfigOwnershipGuard::acquire(&resolved_data_dir).expect("hold resolved data dir");
    let refused = run_acp();
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("Cannot run `zeroclaw acp` while another ZeroClaw process owns"),
        "ownership refusal must name the standalone command: {stderr}"
    );
    assert!(
        !store_path.exists(),
        "refusal must precede opening the ACP store"
    );
    drop(owner);

    let started = run_acp();
    assert!(
        started.status.success(),
        "after ownership release, stdio startup and EOF shutdown must succeed: {}",
        String::from_utf8_lossy(&started.stderr)
    );
    assert!(
        store_path.exists(),
        "successful startup must open the ACP store"
    );

    // The server must retain ownership even after its construction authority is dropped.
    let config = Config {
        data_dir: resolved_data_dir.clone(),
        ..Config::default()
    };
    let authority = LiveConfigAuthority::new_owned(config).expect("own standalone state");
    let server = AcpServer::new_stdio_with_authority(&authority, AcpServerConfig::default(), None);
    drop(authority);
    assert!(matches!(
        ConfigOwnershipGuard::acquire(&resolved_data_dir),
        Err(ConfigOwnershipError::AlreadyOwned { .. })
    ));
    drop(server);
    let _released = ConfigOwnershipGuard::acquire(&resolved_data_dir)
        .expect("dropping the final server owner must release ownership");
}
