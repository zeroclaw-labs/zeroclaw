//! Every shipped runtime preset has to carry the default tool set to the
//! model. A preset's `max_context_tokens` is a history-trimming target, so a
//! tool set larger than that target must not stop the turn; only a request
//! larger than the model's own context window may.
//!
//! The configs come from the real Quickstart apply path, or from the text an
//! earlier release saved, and the turn runs through `agent::run`.

use std::sync::Arc;

use axum::{Router, extract::State, http::StatusCode, routing::post};
use parking_lot::Mutex;
use tempfile::TempDir;
use zeroclaw_config::presets::{
    AgentIdentity, BuilderSubmission, MemoryChoice, ModelProviderChoice, RUNTIME_PRESETS,
    SelectorChoice,
};
use zeroclaw_config::schema::Config;

#[path = "common/install_config_backed.rs"]
mod install_config_backed;

const REPLY: &str = r#"{"id":"chatcmpl-test","object":"chat.completion","created":0,"model":"local-model","choices":[{"index":0,"message":{"role":"assistant","content":"hello from the local model"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;

/// The `local_small` profile as the v0.9.1 Quickstart wrote it to disk.
const SAVED_LOCAL_SMALL_PROFILE: &str = r#"
[runtime_profiles.local_small]
agentic = true
agentic_timeout_secs = 120
compact_context = true
deferred_builtin_tools = false
delegation_timeout_secs = 60
keep_tool_context_turns = 1
max_actions_per_hour = 10
max_context_tokens = 8000
max_cost_per_day_cents = 100
max_delegation_depth = 1
max_history_messages = 20
max_system_prompt_chars = 8000
max_tool_iterations = 4
max_tool_result_chars = 4000
memory_recall_limit = 3
parallel_tools = false
prompt_injection_mode = "compact"
shell_max_memory_mb = 0
shell_timeout_secs = 30
strict_tool_parsing = true
"#;

type Requests = Arc<Mutex<Vec<serde_json::Value>>>;

async fn record_chat(
    State(requests): State<Requests>,
    body: String,
) -> Result<&'static str, StatusCode> {
    let request = serde_json::from_str(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    requests.lock().push(request);
    Ok(REPLY)
}

async fn local_model_server() -> (String, Requests) {
    let requests = Requests::default();
    let app = Router::new()
        .route("/v1/chat/completions", post(record_chat))
        .with_state(Arc::clone(&requests));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/v1", listener.local_addr().unwrap());
    zeroclaw_spawn::spawn!(async move {
        let _ = axum::serve(listener, app.into_make_service()).await;
    });
    (uri, requests)
}

fn place_in(mut config: Config, root: &TempDir) -> Config {
    config.config_path = root.path().join("config.toml");
    config.data_dir = root.path().join("data");
    config.reliability.provider_retries = 0;
    config
}

async fn quickstart_config(root: &TempDir, uri: &str, preset: &str) -> Config {
    let mut config = place_in(Config::default(), root);
    let submission = BuilderSubmission {
        model_provider: SelectorChoice::Fresh(ModelProviderChoice {
            provider_type: "llamacpp".into(),
            alias: "local".into(),
            model: "local-model".into(),
            fields: std::collections::HashMap::from([("uri".to_string(), uri.to_string())]),
        }),
        risk_profile: SelectorChoice::Fresh("balanced".into()),
        runtime_profile: SelectorChoice::Fresh(preset.into()),
        memory: SelectorChoice::Fresh(MemoryChoice::Sqlite),
        channels: vec![],
        peer_groups: vec![],
        agent: AgentIdentity {
            name: "first".into(),
            system_prompt: "You are helpful.".into(),
            personality_file: None,
            personality_files: vec![],
        },
    };
    zeroclaw_runtime::quickstart::apply(submission, &mut config, |_| true)
        .await
        .unwrap_or_else(|errors| panic!("{preset}: Quickstart must apply: {errors:?}"));
    config
}

fn saved_v091_config(root: &TempDir, uri: &str, context_window: Option<usize>) -> Config {
    let window = context_window.map_or_else(String::new, |n| format!("context_window = {n}\n"));
    let saved = format!(
        r#"schema_version = 4
{SAVED_LOCAL_SMALL_PROFILE}
[providers.models.llamacpp.local]
uri = "{uri}"
model = "local-model"
{window}
[risk_profiles.balanced]
level = "supervised"

[agents.first]
enabled = true
model_provider = "llamacpp.local"
risk_profile = "balanced"
runtime_profile = "local_small"
"#
    );
    let config = zeroclaw_config::migration::migrate_to_current(&saved)
        .expect("a saved v0.9.1 config must load");
    place_in(config, root)
}

async fn one_turn(config: Config) -> anyhow::Result<String> {
    zeroclaw_runtime::agent::run(
        config,
        "first",
        Some("hello".to_string()),
        None,
        None,
        None,
        vec![],
        false,
        None,
        None,
        zeroclaw_api::ingress::TurnOrigin::Interactive,
        zeroclaw_runtime::agent::loop_::AgentRunOverrides::default(),
    )
    .await
}

/// Same heuristic the runtime budgets with: about four bytes per token.
fn tool_tokens(request: &serde_json::Value) -> usize {
    request["tools"].to_string().len() / 4
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_shipped_runtime_preset_answers_with_the_default_tool_set() {
    install_config_backed::install();
    for preset in RUNTIME_PRESETS {
        let name = preset.preset_name;
        let root = TempDir::new().unwrap();
        let (uri, requests) = local_model_server().await;
        let config = quickstart_config(&root, &uri, name).await;

        let reply = one_turn(config).await.unwrap_or_else(|error| {
            panic!("the `{name}` preset cannot carry the default tool set: {error:#}")
        });

        assert!(
            reply.contains("hello from the local model"),
            "{name}: {reply}"
        );
        let requests = requests.lock();
        assert_eq!(requests.len(), 1, "{name}: one request per turn");
        assert!(
            tool_tokens(&requests[0]) > 0,
            "{name}: the default tools must travel with the request"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_v091_local_small_config_still_answers() {
    install_config_backed::install();
    let root = TempDir::new().unwrap();
    let (uri, requests) = local_model_server().await;

    let reply = one_turn(saved_v091_config(&root, &uri, None))
        .await
        .expect("a config saved by v0.9.1 must keep answering after an upgrade");

    assert!(reply.contains("hello from the local model"), "{reply}");
    let requests = requests.lock();
    assert_eq!(requests.len(), 1);
    assert!(
        tool_tokens(&requests[0]) > 8_000,
        "the default tools must outgrow the saved 8,000-token budget, or this \
         test no longer covers a budget smaller than the tool set"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_known_model_window_too_small_for_the_tools_is_refused_unsent() {
    install_config_backed::install();
    let root = TempDir::new().unwrap();
    let (uri, requests) = local_model_server().await;

    let error = one_turn(saved_v091_config(&root, &uri, Some(8_192)))
        .await
        .expect_err("a request larger than the configured window must be refused");

    assert_eq!(
        error.to_string(),
        zeroclaw_runtime::i18n::get_required_cli_string("turn-context-window-exceeded-error"),
    );
    assert!(
        requests.lock().is_empty(),
        "nothing may be sent to the model"
    );
}
